//! Limits, draining, and the `Showing N of M` banner.

use std::ops::ControlFlow;

use forgejo_core::error::Result;
use forgejo_core::http::paginate::{Next, Paginator};
use forgejo_core::http::{Client, ItemStream, PageInfo, Paging};
use futures::{StreamExt, TryStreamExt};

use super::emit::Shown;
use crate::global::GlobalOpts;

/// `-L/--limit`'s default, from `docs/porcelain-conventions.md`.
pub const DEFAULT_LIMIT: usize = 30;

/// `-L N`/`--limit N`, or 30.
///
/// A global flag, so every list has both spellings without declaring either. Clamped to at least
/// 1: `-L 0` is not a request anyone means.
pub fn limit(globals: &GlobalOpts) -> usize {
    globals.limit.unwrap_or(DEFAULT_LIMIT).max(1)
}

/// The slice of a collection a list command shows: `--page N` of `--limit` items, or the first
/// `--limit`, or (with `--paginate` and no limit) all of it.
///
/// The one place a list decides how much to fetch, so `--page` means the same thing on every
/// list that accepts it (see `cmd::policy::PAGED`, which refuses it elsewhere).
///
/// # Skipping items, not requesting a page
///
/// `--page 3` skips the first `2 × limit` items of the collection rather than asking the server
/// for `?page=3&limit=…`. Forgejo clamps `limit` to `max_response_items` without saying so, so a
/// server-side page 3 of "30" can be items 101–150 on one instance and 61–90 on another. Walking
/// the collection with [`ItemStream`] (which follows `Link` headers) costs the earlier pages and
/// is right everywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// `--page N`, kept for what an empty page says.
    page: Option<crate::global::Page>,
    skip: usize,
    /// `None` is "to the end": `--paginate` with no limit.
    take: Option<usize>,
}

impl Window {
    /// Every item: for a command that needs the whole collection to answer.
    pub const ALL: Self = Self { page: None, skip: 0, take: None };

    /// The window the user asked for.
    pub fn new(globals: &GlobalOpts) -> Self {
        let take =
            if globals.paginate && globals.limit.is_none() { None } else { Some(limit(globals)) };
        let skip = match (globals.page, take) {
            (Some(page), Some(per_page)) => page.items_before(per_page),
            // `--page` with `--paginate` is refused before any command runs.
            (Some(_), None) | (None, _) => 0,
        };
        Self { page: globals.page, skip, take }
    }

    /// The window for a list shown whole by default: one the server answers in a single
    /// response (quota rules), or one that is wrong when cut unasked (a pull request's files).
    /// Only `--limit` or `--page` narrows it.
    pub fn whole(globals: &GlobalOpts) -> Self {
        if globals.limit.is_none() && globals.page.is_none() {
            Self::ALL
        } else {
            Self::new(globals)
        }
    }

    /// The `--page` this window was asked for, if any.
    pub fn page(self) -> Option<crate::global::Page> {
        self.page
    }

    /// Whether this window starts past the first item, so a short result says nothing about
    /// the collection's size.
    pub fn skips(self) -> bool {
        self.skip > 0
    }

    /// What to say when the window holds nothing: `page 3 is empty (41 total)` when a page past
    /// the end was asked for, `otherwise` for a collection that really is empty.
    pub fn empty_note(self, total: Option<u64>, otherwise: String) -> String {
        match (self.page.filter(|_| self.skips()), total) {
            (Some(page), Some(total)) => {
                format!("page {} is empty ({total} total)", page.get())
            }
            (Some(page), None) => format!("page {} is empty", page.get()),
            (None, _) => otherwise,
        }
    }

    /// How many items of the collection come before the end of this window.
    pub fn end(self) -> usize {
        self.skip.saturating_add(self.cap())
    }

    /// The most items this window holds, for a banner or a truncation probe; `usize::MAX` when it
    /// runs to the end.
    pub fn cap(self) -> usize {
        self.take.unwrap_or(usize::MAX)
    }

    /// `stream`'s items in this window, and whether there are more after them. It reads one item
    /// further to know, and no further than that.
    pub async fn drain_and_peek<T, S>(self, stream: S) -> Result<(Vec<T>, bool)>
    where
        S: futures::Stream<Item = Result<T>>,
    {
        let further = Self { take: self.take.map(|n| n.saturating_add(1)), ..self };
        let mut items = further.drain(stream).await?;
        let more = items.len() > self.cap();
        items.truncate(self.cap());
        Ok((items, more))
    }

    /// Narrow a stream of results to the window.
    ///
    /// Only items count towards the skip. An error is passed through wherever it occurs —
    /// skipping it would turn a failed fetch of page 1 into "page 3 is empty" and exit 0.
    pub fn apply<T, S>(self, stream: S) -> impl futures::Stream<Item = Result<T>>
    where
        S: futures::Stream<Item = Result<T>>,
    {
        let mut to_skip = self.skip;
        stream
            .filter(move |item| {
                let skip = item.is_ok() && to_skip > 0;
                if skip {
                    to_skip -= 1;
                }
                std::future::ready(!skip)
            })
            .take(self.cap())
    }

    /// Drain a stream through the window.
    pub async fn drain<T, S>(self, stream: S) -> Result<Vec<T>>
    where
        S: futures::Stream<Item = Result<T>>,
    {
        self.apply(stream).try_collect().await
    }

    /// Walk a search endpoint through the window: one whose typed method answers a single page
    /// inside an envelope (`{"data": [...]}`), for which there is no
    /// [`ItemStream`].
    ///
    /// `fetch` is that method, given `page` and `limit`, and returns the page's items with the
    /// collection's size if the envelope holds one. Also returns that size.
    ///
    /// The stopping rules are [`Paginator`]'s. A page shorter than was asked for is not one of
    /// them, whatever the instance says it allows: an endpoint may have a page size of its own, as
    /// wiki revisions do (`[git] COMMITS_RANGE_SIZE`), and the rest of the list would be lost. A
    /// collection of one page whose envelope has no total costs a second request instead.
    pub async fn pages<T, F, Fut>(self, client: &Client, fetch: F) -> Result<(Vec<T>, Option<u64>)>
    where
        T: PartialEq,
        F: Fn(i32, Option<i32>) -> Fut,
        Fut: Future<Output = Result<(Vec<T>, Option<u64>)>>,
    {
        self.walk(client, fetch, None).await
    }

    /// [`Window::pages`] for a search the server cannot narrow far enough: only what `keep` keeps
    /// counts towards the window, so pages are read until it is full or the collection ends. They
    /// are as large as the instance allows, since how many hold what is kept is not known.
    pub async fn pages_where<T, F, Fut>(
        self,
        client: &Client,
        fetch: F,
        keep: &dyn Fn(&T) -> bool,
    ) -> Result<Vec<T>>
    where
        T: PartialEq,
        F: Fn(i32, Option<i32>) -> Fut,
        Fut: Future<Output = Result<(Vec<T>, Option<u64>)>>,
    {
        Ok(self.walk(client, fetch, Some(keep)).await?.0)
    }

    async fn walk<T, F, Fut>(
        self,
        client: &Client,
        fetch: F,
        keep: Option<&dyn Fn(&T) -> bool>,
    ) -> Result<(Vec<T>, Option<u64>)>
    where
        T: PartialEq,
        F: Fn(i32, Option<i32>) -> Fut,
        Fut: Future<Output = Result<(Vec<T>, Option<u64>)>>,
    {
        let wanted = self.take.map(|n| self.skip.saturating_add(n));
        // The items to read, known only when all of them count.
        let end = wanted.filter(|_| keep.is_none());
        let allowed = client
            .capabilities()
            .await
            .ok()
            .filter(|c| c.settings_known)
            .map(|c| usize::try_from(c.max_response_items).unwrap_or(usize::MAX).max(1));
        let per_page = match (end, allowed) {
            (Some(end), Some(allowed)) => Some(end.min(allowed)),
            (end, allowed) => end.or(allowed),
        };
        let mut paginator = Paginator::new(end);
        let mut items: Vec<T> = Vec::new();
        let mut before = 0;
        let mut kept = 0usize;
        let mut page = 1;
        loop {
            let limit = per_page.map(|n| i32::try_from(n).unwrap_or(i32::MAX));
            let (found, total) = fetch(page, limit).await?;
            // An instance that ignores `page` answers the first one for ever.
            if !found.is_empty() && items[before..] == found[..] {
                break;
            }
            let info =
                PageInfo { links: Default::default(), total_count: total, returned: found.len() };
            before = items.len();
            if let Some(keep) = keep {
                kept += found.iter().filter(|item| keep(item)).count();
            }
            items.extend(found);
            if keep.is_some() && wanted.is_some_and(|wanted| kept >= wanted) {
                break;
            }
            match paginator.advance(&info)? {
                Next::Stop(_) => break,
                Next::Url(_) | Next::Page(_) => page += 1,
            }
        }
        if let Some(keep) = keep {
            items.retain(|item| keep(item));
        }
        self.apply_vec(&mut items);
        Ok((items, paginator.total_count))
    }

    /// The items inside the window of a collection the server answers whole, and its size.
    pub fn of_whole<T>(self, mut items: Vec<T>) -> Fetched<T> {
        let total = Some(items.len() as u64);
        self.apply_vec(&mut items);
        Fetched { items, total, window: self }
    }

    /// Narrow a list already in memory to the window.
    pub fn apply_vec<T>(self, items: &mut Vec<T>) {
        items.drain(..self.skip.min(items.len()));
        items.truncate(self.cap());
    }
}

/// A list as [`fetch`] left it: the window's items, and how big the collection is when that is
/// known.
#[derive(Debug)]
pub struct Fetched<T> {
    /// The items inside the window, in the server's order.
    pub items: Vec<T>,
    /// The collection's size: counted when the window held all of it, asked for when the window
    /// came back full, `None` when the server would not say or the output is machine-readable.
    pub total: Option<u64>,
    /// The window the items were drained through, for what an empty page says.
    pub window: Window,
}

impl<T> Fetched<T> {
    /// [`Shown::counted`] for these items: `Showing N of M noun`, and for an empty page past the
    /// end `page 3 is empty (41 total)` rather than `no noun`.
    pub fn counted<'a>(&self, noun: &'a str) -> Shown<'a> {
        Shown::counted(noun).total(self.total).window(self.window)
    }
}

/// The one fetch for a list [`ItemStream`] can walk. The collection is walked through `stream`
/// (which follows the `Link` header, so a server that clamps its page size loses nothing) and
/// narrowed to `window`; `probe`, the operation's `_page` twin, is asked for the collection's size
/// only when the window came back full and a person will read the banner. See
/// [`total_if_truncated`].
pub async fn fetch<T, P, Fut>(
    globals: &GlobalOpts,
    window: Window,
    stream: ItemStream<T>,
    probe: P,
) -> Result<Fetched<T>>
where
    P: FnOnce(Paging) -> Fut,
    Fut: Future<Output = Result<(Vec<T>, PageInfo)>>,
{
    let items = window.drain(stream).await?;
    let total = if globals.wants_machine_output() {
        None
    } else {
        total_if_truncated(items.len(), window, probe).await
    };
    Ok(Fetched { items, total, window })
}

/// How an [`envelope`] walk ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Walked {
    /// The collection ran out: an empty page, or as many items as its `total_count`.
    Ended,
    /// The caller's `visit` stopped it.
    Stopped,
    /// `max_pages` pages were read and the collection went on.
    Capped,
}

/// Walk an endpoint that wraps each page in `{total_count, <items>}` — the Actions routes —
/// which [`ItemStream`] cannot follow, from page 1.
///
/// `fetch(page)` reads one page and answers its items and `total_count`; the page size is the
/// caller's, on its query. Each page's items go to `visit`, whose `Break` ends the walk (a match
/// found, a page past what can match). Otherwise the walk ends on an empty page or once
/// `total_count` items were seen, and after `max_pages` pages when that is given.
pub async fn envelope<T>(
    max_pages: Option<i32>,
    mut fetch: impl AsyncFnMut(i32) -> Result<(Vec<T>, i64)>,
    mut visit: impl FnMut(Vec<T>) -> ControlFlow<()>,
) -> Result<Walked> {
    let mut seen: i64 = 0;
    let mut page: i32 = 1;
    loop {
        if max_pages.is_some_and(|max| page > max) {
            return Ok(Walked::Capped);
        }
        let (items, total) = fetch(page).await?;
        let got = items.len();
        seen = seen.saturating_add(i64::try_from(got).unwrap_or(i64::MAX));
        if visit(items).is_break() {
            return Ok(Walked::Stopped);
        }
        if got == 0 || seen >= total {
            return Ok(Walked::Ended);
        }
        page = page.saturating_add(1);
    }
}

/// `Showing 2 of 40 webhooks`, or `Showing 2 webhooks` when the server did not send
/// `x-total-count`.
///
/// Claiming a total we were not given would be worse than omitting it: the Forgejo API sends
/// `x-total-count` on some collections and not others, and `Showing 2 of 2` on a truncated list
/// is a lie a user would act on.
///
/// **This always announces the count**; [`truncation_banner`] announces only when rows were left
/// out. Both spellings exist in the tool and this module is where the difference is visible
/// instead of being an accident of which group you are in — see that function's docs.
pub fn banner(shown: usize, total: Option<u64>, noun: &str) -> String {
    match total {
        Some(t) if t as usize > shown => format!("Showing {shown} of {t} {noun}"),
        _ => format!("Showing {shown} {noun}"),
    }
}

/// `Showing 30 of 94 pull requests`, or nothing at all when the list is complete.
///
/// The other half of the banner question, and a deliberate divergence rather than an oversight:
/// `pr`, `repo` and `run` treat `Showing 30 of 30` as noise and print nothing, while `admin`,
/// `webhook`, `times` and the rest always state the count. Unifying the two is a product
/// decision about how chatty the tool is, not a refactor, so both live here under names that
/// say which is which.
pub fn truncation_banner(shown: usize, total: Option<usize>, noun: &str) -> Option<String> {
    match total {
        Some(t) if t > shown => Some(format!("Showing {shown} of {t} {noun}")),
        _ => None,
    }
}

/// The collection's real size, for a list that was drained from a capped [`ItemStream`].
///
/// A capped stream cannot say how many rows it withheld. It stops at the cap, and the
/// `x-total-count` its pages carried was consumed by the paginator and dropped — `ItemStream` is
/// a bare `Stream` with nowhere to hang a total. So when the list came back *full*, meaning there
/// may well be more behind it, the count is asked for directly: the operation's `_page` twin, one
/// item wide, purely for its header. `probe` is that call with the [`Paging`] supplied.
///
/// Three properties are deliberate:
///
/// - **It costs a request only when the list was truncated.** A list shorter than its cap is the
///   whole collection and already knows its own size, which is the answer returned without asking
///   anybody. `--paginate` with no `--limit` lands here too, because its cap is `usize::MAX`.
/// - **It never fails the listing.** A probe that is refused, 404s, or comes back without the
///   header yields `None`, and the banner falls back to `Showing N` — the wording it had before.
///   Turning a successful list into an error over a cosmetic header would be a poor trade.
/// - **Machine output never reaches it.** `--json`/`--jq`/`--template` return before the banner
///   is built, so no request is spent on a line nobody prints.
///
/// Why not fetch the list itself through the `_page` twin, which reads `x-total-count` for free?
/// Because that call takes `limit` as a page size, and Forgejo silently clamps it to
/// `max_response_items`, so `-L 100` on a 50-item instance would quietly return 50. The lists here
/// follow the `Link` header through `ItemStream` precisely to avoid that, and keeping the total on
/// a separate probe is what lets them keep doing so. [`fetch`] puts the two together.
async fn total_if_truncated<T, F, Fut>(shown: usize, window: Window, probe: F) -> Option<u64>
where
    F: FnOnce(Paging) -> Fut,
    Fut: std::future::Future<Output = Result<(Vec<T>, PageInfo)>>,
{
    // A short list is the whole collection only when it started at the first item; page 3
    // coming back short says nothing about how many came before it.
    if shown < window.cap() && !window.skips() {
        return Some(shown as u64);
    }
    probe(Paging::limit(1)).await.ok().and_then(|(_, info)| info.total_count)
}

/// `"s"` unless there is exactly one.
///
/// The count to pass is the **collection's**, not the page's: `Showing 1 of 61 labels` is right
/// and `Showing 1 of 61 label` is not.
pub fn plural_s(n: u64) -> &'static str {
    if n == 1 { "" } else { "s" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgejo_core::error::usage;
    use forgejo_core::http::transport::Canned;

    /// A list that arrives whole is cut only when asked: 30 of 40 quota rules shown for want of
    /// a `--limit` would hide ten for no request saved.
    #[test]
    fn a_whole_list_is_cut_only_by_a_limit_or_a_page() {
        let cut = |g: &GlobalOpts| {
            let mut items: Vec<u32> = (1..=40).collect();
            Window::whole(g).apply_vec(&mut items);
            (items.first().copied(), items.len())
        };
        assert_eq!(cut(&GlobalOpts::default()), (Some(1), 40));
        assert_eq!(cut(&GlobalOpts { limit: Some(3), ..GlobalOpts::default() }), (Some(1), 3));
        let page_2 = GlobalOpts { page: "2".parse().ok(), ..GlobalOpts::default() };
        assert_eq!(cut(&page_2), (Some(31), 10));
        let page_9 = GlobalOpts { page: "9".parse().ok(), ..GlobalOpts::default() };
        assert_eq!(cut(&page_9), (None, 0));
        assert_eq!(
            Window::whole(&page_9).empty_note(Some(40), "no rules".into()),
            "page 9 is empty (40 total)"
        );
    }

    #[test]
    fn a_window_is_page_n_of_limit_items() {
        use crate::global::Page;
        let page = |n: &str| n.parse::<Page>().ok();
        let w = Window::new(&GlobalOpts::default());
        assert_eq!((w.skip, w.take), (0, Some(DEFAULT_LIMIT)));

        let g = GlobalOpts { page: page("3"), ..GlobalOpts::default() };
        assert_eq!((Window::new(&g).skip, Window::new(&g).take), (60, Some(30)));
        assert_eq!(
            (Window::new(&with(10, &g)).skip, Window::new(&with(10, &g)).take),
            (20, Some(10))
        );

        let g = GlobalOpts { paginate: true, ..GlobalOpts::default() };
        assert_eq!((Window::new(&g).skip, Window::new(&g).take), (0, None));
        assert_eq!(Window::new(&with(5, &g)).cap(), 5, "-L still caps a --paginate walk");

        let mut items: Vec<u32> = (1..=100).collect();
        Window::new(&GlobalOpts { limit: Some(10), page: page("2"), ..GlobalOpts::default() })
            .apply_vec(&mut items);
        assert_eq!(items, (11..=20).collect::<Vec<_>>());

        let mut short = vec![1, 2, 3];
        Window::new(&GlobalOpts { limit: Some(10), page: page("2"), ..GlobalOpts::default() })
            .apply_vec(&mut short);
        assert!(short.is_empty(), "a page past the end is empty, not an error");
    }

    /// Bug this prevents: `--page 2` asking the server for its page 2, which is items 51–100 on an
    /// instance that clamps every page to 50 and 31–60 on one that honours `limit=30`. The window
    /// counts items, so page 2 of 30 is 31–60 whatever the server's page size.
    #[tokio::test]
    async fn page_two_is_the_second_slice_of_items_whatever_the_server_page_size() {
        use crate::cmd::support::testing;
        let fake =
            testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/labels", |call| {
                // A server that ignores `limit` and serves 50 a page, 100 in all.
                let page: usize =
                    call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let ids: Vec<String> = ((page - 1) * 50 + 1..=page * 50)
                    .filter(|n| *n <= 100)
                    .map(|n| format!(r#"{{"id":{n}}}"#))
                    .collect();
                Canned::json(200, format!("[{}]", ids.join(",")))
            });
        let api = testing::api(std::sync::Arc::new(fake));
        let g = GlobalOpts { page: "2".parse().ok(), ..GlobalOpts::default() };
        let labels = Window::new(&g)
            .drain(api.issue().list_labels("o", "r", &Default::default()))
            .await
            .unwrap();
        let ids: Vec<i64> = labels.iter().map(|l| l.id.get()).collect();
        assert_eq!(ids, (31..=60).collect::<Vec<i64>>());
    }

    /// Bug this prevents: a page-1 fetch that fails being skipped as if it were an item, so
    /// `--page 3` reported an empty page and exited 0 instead of failing.
    #[tokio::test]
    async fn an_error_inside_the_skipped_items_is_not_skipped() {
        let items: Vec<Result<u32>> =
            vec![Ok(1), Err(forgejo_core::error::usage("the server refused page 1")), Ok(2), Ok(3)];
        let w = Window::new(&GlobalOpts {
            limit: Some(1),
            page: "3".parse().ok(),
            ..GlobalOpts::default()
        });
        let got: Vec<Result<u32>> = w.apply(futures::stream::iter(items)).collect().await;
        assert!(got.first().is_some_and(Result::is_err), "the error surfaces first: {got:?}");

        let ok: Vec<Result<u32>> = vec![Ok(1), Ok(2), Ok(3)];
        let got: Vec<u32> = w.apply(futures::stream::iter(ok)).map(|r| r.unwrap()).collect().await;
        assert_eq!(got, vec![3], "page 3 of 1 is the third item");
    }

    /// A server of `n` labels that honours `limit` up to 50 a page, sends `x-total-count`, and
    /// ends the collection with an empty page.
    fn labels_server(n: usize) -> std::sync::Arc<forgejo_core::http::FakeTransport> {
        use crate::cmd::support::testing;
        let fake =
            testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/labels", move |call| {
                let per: usize =
                    call.query_param("limit").and_then(|l| l.parse().ok()).unwrap_or(50).min(50);
                let page: usize =
                    call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let ids: Vec<String> = ((page - 1) * per + 1..=page * per)
                    .filter(|i| *i <= n)
                    .map(|i| format!(r#"{{"id":{i}}}"#))
                    .collect();
                Canned::json(200, format!("[{}]", ids.join(",")))
                    .with_header("x-total-count", n.to_string())
            });
        std::sync::Arc::new(fake)
    }

    /// `fetch` over [`labels_server`]: the ids it kept, its total, and whether it spent a request
    /// on the one-item total probe.
    async fn fetched(n: usize, g: GlobalOpts) -> (Vec<i64>, Option<u64>, bool) {
        use crate::cmd::support::testing;
        let fake = labels_server(n);
        let api = testing::api(fake.clone());
        let q = Default::default();
        let ops = api.issue();
        let got = fetch(&g, Window::new(&g), ops.list_labels("o", "r", &q), |p| {
            ops.list_labels_page("o", "r", &q, p)
        })
        .await
        .unwrap();
        let probed = testing::calls(&fake, "GET", "/api/v1/repos/o/r/labels")
            .iter()
            .any(|c| c.query_param("limit") == Some("1"));
        (got.items.iter().map(|l| l.id.get()).collect(), got.total, probed)
    }

    /// Bug this prevents: a list fetched as one `?limit=30` page, which a server that clamps its
    /// page size answers short; and a total claimed for a list that was cut off.
    #[tokio::test]
    async fn with_no_flags_fetch_shows_the_first_thirty_and_asks_for_the_total() {
        let (ids, total, probed) = fetched(100, GlobalOpts::default()).await;
        assert_eq!(ids, (1..=30).collect::<Vec<i64>>());
        assert_eq!((total, probed), (Some(100), true));

        let (ids, total, probed) = fetched(7, GlobalOpts::default()).await;
        assert_eq!(ids.len(), 7);
        assert_eq!((total, probed), (Some(7), false), "a short list is its own total");
    }

    /// Bug this prevents: `--paginate` stopping at one page on the lists that used to fetch
    /// `?limit=30` without it, and reporting the cut-off length as the collection's size.
    #[tokio::test]
    async fn paginate_walks_to_the_end_and_a_limit_still_caps_it() {
        let all = GlobalOpts { paginate: true, ..GlobalOpts::default() };
        let (ids, total, probed) = fetched(120, all.clone()).await;
        assert_eq!(ids, (1..=120).collect::<Vec<i64>>(), "every page, past the server's 50");
        assert_eq!((total, probed), (Some(120), false));

        let (ids, total, probed) = fetched(120, with(70, &all)).await;
        assert_eq!(ids, (1..=70).collect::<Vec<i64>>());
        assert_eq!((total, probed), (Some(120), true), "70 of 120, not 70 of 70");
    }

    #[tokio::test]
    async fn page_two_is_the_second_window_and_its_total_is_asked_for() {
        let g = GlobalOpts { page: "2".parse().ok(), ..GlobalOpts::default() };
        let (ids, total, _) = fetched(100, g.clone()).await;
        assert_eq!(ids, (31..=60).collect::<Vec<i64>>());
        assert_eq!(total, Some(100));

        let (ids, total, _) = fetched(20, g).await;
        assert!(ids.is_empty());
        assert_eq!(total, Some(20), "a page past the end still knows the collection's size");
    }

    /// Bug this prevents: spending a request on a banner that machine output never prints.
    #[tokio::test]
    async fn machine_output_never_probes_for_a_total() {
        let g = GlobalOpts { json: Some("id".into()), ..GlobalOpts::default() };
        let (ids, total, probed) = fetched(100, g).await;
        assert_eq!(ids.len(), 30);
        assert_eq!((total, probed), (None, false));
    }

    #[test]
    fn an_empty_page_past_the_end_names_the_page_in_the_count_banner() {
        let fetched = |page: Option<&str>| Fetched::<u8> {
            items: Vec::new(),
            total: Some(41),
            window: Window::new(&GlobalOpts {
                page: page.and_then(|p| p.parse().ok()),
                ..GlobalOpts::default()
            }),
        };
        // `Shown` keeps its fields private; its `Debug` is the cheapest honest comparison.
        assert_eq!(
            format!("{:?}", fetched(Some("3")).counted("webhooks")),
            format!(
                "{:?}",
                Shown::counted("webhooks").total(Some(41)).when_empty("page 3 is empty (41 total)")
            )
        );
        assert_eq!(
            format!("{:?}", fetched(None).counted("webhooks")),
            format!("{:?}", Shown::counted("webhooks").total(Some(41)))
        );
    }

    /// Pages of an envelope endpoint: `pages[i]` is page `i + 1`'s items, every page claiming
    /// `total`. Returns the walk's end and the pages it asked for.
    async fn walk(
        pages: &[&[u32]],
        total: i64,
        max: Option<i32>,
        mut visit: impl FnMut(Vec<u32>) -> ControlFlow<()>,
    ) -> (Walked, Vec<i32>) {
        let mut asked = Vec::new();
        let walked = envelope(
            max,
            async |page: i32| {
                asked.push(page);
                let items = usize::try_from(page - 1)
                    .ok()
                    .and_then(|i| pages.get(i))
                    .map(|p| p.to_vec())
                    .unwrap_or_default();
                Ok((items, total))
            },
            &mut visit,
        )
        .await
        .unwrap();
        (walked, asked)
    }

    #[tokio::test]
    async fn an_envelope_walk_ends_at_total_count_or_an_empty_page() {
        let all = |_: Vec<u32>| ControlFlow::Continue(());
        assert_eq!(walk(&[&[1, 2], &[3]], 3, None, all).await, (Walked::Ended, vec![1, 2]));
        assert_eq!(
            walk(&[&[1, 2], &[3]], 99, None, all).await,
            (Walked::Ended, vec![1, 2, 3]),
            "a total that overstates ends on the empty page"
        );
    }

    #[tokio::test]
    async fn an_envelope_walk_stops_where_visit_says_and_caps_at_max_pages() {
        let pages: &[&[u32]] = &[&[1], &[2], &[3], &[4]];
        let stop_at_two = |items: Vec<u32>| {
            if items.contains(&2) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        };
        assert_eq!(walk(pages, 4, None, stop_at_two).await, (Walked::Stopped, vec![1, 2]));
        let all = |_: Vec<u32>| ControlFlow::Continue(());
        assert_eq!(walk(pages, 4, Some(3), all).await, (Walked::Capped, vec![1, 2, 3]));
        assert_eq!(
            walk(pages, 3, Some(3), all).await,
            (Walked::Ended, vec![1, 2, 3]),
            "the last allowed page ending the collection is not a cap"
        );
    }

    #[test]
    fn the_limit_is_the_flag_or_thirty_and_never_zero() {
        assert_eq!(limit(&with(5, &GlobalOpts::default())), 5);
        assert_eq!(limit(&GlobalOpts::default()), DEFAULT_LIMIT);
        // 0 items is not a request anyone means.
        assert_eq!(limit(&with(0, &GlobalOpts::default())), 1);
    }

    /// Bug this prevents: printing `Showing 2 of 2` for a list that was truncated, or inventing
    /// a total for a collection whose response carried no `x-total-count`.
    #[test]
    fn the_banner_only_claims_a_total_it_was_given() {
        assert_eq!(banner(2, Some(40), "webhooks"), "Showing 2 of 40 webhooks");
        assert_eq!(banner(2, None, "webhooks"), "Showing 2 webhooks");
        assert_eq!(banner(2, Some(2), "webhooks"), "Showing 2 webhooks");
    }

    /// Bug this prevents: spending a request on a total for a list that was never truncated,
    /// and — the reported bug — reporting no total at all for one that was.
    #[tokio::test]
    async fn the_total_is_free_for_a_short_list_and_probed_only_for_a_full_one() {
        let probed = std::cell::Cell::new(0);
        let probe = |_p: Paging| {
            probed.set(probed.get() + 1);
            std::future::ready(Ok((
                Vec::<u8>::new(),
                PageInfo { links: Default::default(), total_count: Some(61), returned: 1 },
            )))
        };

        // Short of the cap: the list is the whole collection, and nobody is asked.
        assert_eq!(total_if_truncated(7, cap_window(30), probe).await, Some(7));
        assert_eq!(probed.get(), 0, "a short list must not cost a request");

        // Full: there may be more, so the collection is asked how many.
        assert_eq!(total_if_truncated(30, cap_window(30), probe).await, Some(61));
        assert_eq!(probed.get(), 1);

        // `--paginate` with no `--limit` runs to the end and so never probes.
        let all = Window::new(&GlobalOpts { paginate: true, ..GlobalOpts::default() });
        assert_eq!(total_if_truncated(94, all, probe).await, Some(94));
        assert_eq!(probed.get(), 1);

        // Bug this prevents: a short last page reported as the size of the whole collection.
        // Page 3 holding 7 says nothing about the 60 before it, so the collection is asked.
        let page3 = Window::new(&GlobalOpts { page: "3".parse().ok(), ..GlobalOpts::default() });
        assert_eq!(total_if_truncated(7, page3, probe).await, Some(61));
        assert_eq!(probed.get(), 2);
    }

    fn with(limit: usize, globals: &GlobalOpts) -> GlobalOpts {
        GlobalOpts { limit: Some(limit), ..globals.clone() }
    }

    /// A window of `cap` items from the first.
    fn cap_window(cap: usize) -> Window {
        Window::new(&with(cap, &GlobalOpts::default()))
    }

    #[test]
    fn an_empty_page_past_the_end_says_so_instead_of_calling_the_collection_empty() {
        let page =
            |n: &str| Window::new(&GlobalOpts { page: n.parse().ok(), ..GlobalOpts::default() });
        assert_eq!(
            page("3").empty_note(Some(41), "no open issues".into()),
            "page 3 is empty (41 total)"
        );
        assert_eq!(page("3").empty_note(None, "no open issues".into()), "page 3 is empty");
        assert_eq!(page("1").empty_note(Some(0), "no open issues".into()), "no open issues");
        let plain = Window::new(&GlobalOpts::default());
        assert_eq!(plain.empty_note(Some(0), "no open issues".into()), "no open issues");
    }

    /// Bug this prevents: a banner probe that fails taking the whole listing down with it. The
    /// rows were fetched successfully; only the header is missing.
    #[tokio::test]
    async fn a_failed_probe_costs_the_total_and_nothing_else() {
        let refused = |_p: Paging| std::future::ready(Err(usage("no".to_owned())));
        assert_eq!(total_if_truncated::<u8, _, _>(30, cap_window(30), refused).await, None);
        assert_eq!(banner(30, None, "labels"), "Showing 30 labels");
    }

    #[test]
    fn plurals_follow_the_collection_not_the_page() {
        assert_eq!(
            banner(1, Some(61), &format!("label{} in acme/w", plural_s(61))),
            "Showing 1 of 61 labels in acme/w"
        );
        assert_eq!(
            banner(1, Some(1), &format!("label{} in acme/w", plural_s(1))),
            "Showing 1 label in acme/w"
        );
    }

    /// Bug this prevents: a `Showing 30 of 30` banner on every complete list, which is noise,
    /// and a missing one when the list really was truncated.
    #[test]
    fn the_truncation_banner_only_appears_when_something_was_left_out() {
        assert_eq!(
            truncation_banner(30, Some(94), "pull requests").as_deref(),
            Some("Showing 30 of 94 pull requests")
        );
        assert_eq!(truncation_banner(30, Some(30), "pull requests"), None);
        assert_eq!(truncation_banner(30, None, "pull requests"), None);
    }
}
