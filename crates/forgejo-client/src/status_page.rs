//! A commit's combined status with its page's headers, hand-written beside the generated method.
//!
//! The generated `get_combined_status_by_ref` answers the document alone. The route pages its
//! `statuses` and says how many there are only in `x-total-count`, which a walk over its pages
//! needs to end without asking for one more, empty, page. This sends the same request (route,
//! scope, query) through the same [`Client`](forgejo_core::http::Client).

use forgejo_core::Result;
use forgejo_core::http::{PageInfo, Request, encode};

use crate::Api;

impl Api {
    /// `GET /repos/{owner}/{repo}/commits/{ref}/status`, with what its headers said.
    pub async fn combined_status_page(
        &self,
        owner: &str,
        repo: &str,
        r#ref: &str,
        query: &crate::query::RepoGetCombinedStatusByRefQuery,
    ) -> Result<(forgejo_model::CombinedStatus, PageInfo)> {
        let req = query.apply(
            Request::get(format!(
                "/repos/{}/{}/commits/{}/status",
                encode::seg(owner)?,
                encode::seg(repo)?,
                encode::path_like(r#ref)?
            ))
            .scope("read:repository"),
        );
        self.client().json_paged(req).await
    }
}
