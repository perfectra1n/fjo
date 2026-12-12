# Changelog

## [0.3.5](https://github.com/perfectra1n/fjo/compare/v0.3.4...v0.3.5) (2026-12-12)


### Features

* add fjo upgrade to update the installed binary ([29f8aac](https://github.com/perfectra1n/fjo/commit/29f8aac68635917d86b482d7ca203d43f9f41caa))
* **core:** add self-update outcomes to the error taxonomy ([1696aa5](https://github.com/perfectra1n/fjo/commit/1696aa5afa761e722c0e4012bf68ac269eaae87e))
* **upgrade:** add fjo upgrade to replace the binary with a release ([a1bb0e3](https://github.com/perfectra1n/fjo/commit/a1bb0e35afbe5573e6139b2cf73f1d2b5e0080f7))


### Continuous Integration

* **release:** publish a bare binary per target for fjo upgrade ([1e781c7](https://github.com/perfectra1n/fjo/commit/1e781c774ead90046f044e9fda5deb90f916bda1))

## [0.3.4](https://github.com/perfectra1n/fjo/compare/v0.3.3...v0.3.4) (2026-12-12)


### Bug Fixes

* **deps:** update serde, serde_json and pin-project-lite ([ce132bb](https://github.com/perfectra1n/fjo/commit/ce132bb40a3db13e7e95260a25cef049f7395f52))


### Code Refactoring

* **cli:** keep the missing-comment hint naming fjo ([9eb8e35](https://github.com/perfectra1n/fjo/commit/9eb8e35d3b76290028ab26505a8e6c8d9ee1371c))
* make this repository Forgejo-only again ([6db8f26](https://github.com/perfectra1n/fjo/commit/6db8f263b68c6d4eb3186fdf60aa2e4ef84dd00c))
* make this repository Forgejo-only again ([165073d](https://github.com/perfectra1n/fjo/commit/165073d7da6e2dc49c7485b02efc645c4ce5425e))


### Documentation

* describe one tool, and point to gea's repository ([9796433](https://github.com/perfectra1n/fjo/commit/9796433f83232729f20c12737d71efa3175daf8e))


### Continuous Integration

* update mise-action to v5.3.0 ([939327f](https://github.com/perfectra1n/fjo/commit/939327f3e0537be2b1458aed8bf23b5696c0d6a1))
* use one mise-action version in every workflow ([c6e6bd3](https://github.com/perfectra1n/fjo/commit/c6e6bd3c508310e87c19d11ed275d0167ca75c7d))


### Miscellaneous Chores

* **gea:** forward gea's old install address to its repository ([a1b85ee](https://github.com/perfectra1n/fjo/commit/a1b85eeadd2dbce230a58b9fd874b758d6d53633))
* **spec:** bump vendored Forgejo spec to v17.0.3 (no API change) ([766261a](https://github.com/perfectra1n/fjo/commit/766261a69927af752b4fc856cbc440df97e8a108))
* **spec:** bump vendored Forgejo spec to v17.0.3 (no API change) ([9e36a71](https://github.com/perfectra1n/fjo/commit/9e36a71c7c31156a35694c0a2d1b4a6837118d0c))

## [0.3.3](https://github.com/perfectra1n/fjo/compare/v0.3.2...v0.3.3) (2026-11-29)


### Bug Fixes

* **cli:** name the running tool in the missing-comment hint ([fc572e3](https://github.com/perfectra1n/fjo/commit/fc572e30cdc26fa0ecf183e810d20c9fe00b11ef))
* **ratchets:** keep shared code in view after a forge-gated parameter ([2904f13](https://github.com/perfectra1n/fjo/commit/2904f139afe8bc81fced2f5277d40c7788c3eb5b))
* **release:** stop one tool's release from releasing the other ([31c0ac4](https://github.com/perfectra1n/fjo/commit/31c0ac4582232cef64f391c7d829b078b7d36615))


### Code Refactoring

* build fjo and gea from one Cargo workspace ([c440f6d](https://github.com/perfectra1n/fjo/commit/c440f6d60c2d87ae055e7a00655a1656eaf45bc5))
* build fjo and gea from one shared source tree ([6cc89a2](https://github.com/perfectra1n/fjo/commit/6cc89a21869a4c6f9ee2b4bf46e279c7a5c9288d))
* **cli,xtask:** build fjo and gea from one source tree ([7231c69](https://github.com/perfectra1n/fjo/commit/7231c69f428ba0f52cac1794a6a3b7372ee63650))
* **cli:** build the ci commands for both forges from one source ([37ebc46](https://github.com/perfectra1n/fjo/commit/37ebc46d504e65a69b5b9ee77944956759dcf264))
* **cli:** build the pr and issue commands for both forges from one source ([db88b49](https://github.com/perfectra1n/fjo/commit/db88b4955fd4f94a86cae95be3f40904b5820f09))
* **cli:** share cmd modules nodeinfo through workflow between fjo and gea ([0c36927](https://github.com/perfectra1n/fjo/commit/0c3692713e1432825da1def6f1245f001d493988))
* **cli:** share the a-m command modules between fjo and gea ([8209d8a](https://github.com/perfectra1n/fjo/commit/8209d8a8b0566b393a0d821ae1fb77e4550751d6))
* **cli:** share the admin and support command sources between fjo and gea ([76a0320](https://github.com/perfectra1n/fjo/commit/76a0320b86ab1f6c91e82de1c479ac61d6812f04))
* **cli:** share the auth, times, wiki and workflow command sources between fjo and gea ([d58d9d7](https://github.com/perfectra1n/fjo/commit/d58d9d7a819fc50ca4e928e272a1de19b5b31896))
* **cli:** share the entry point, api, output and integration tests between fjo and gea ([1eb6123](https://github.com/perfectra1n/fjo/commit/1eb6123ee645142f11e425c1eecc2072ac6c301b))
* **cli:** share the repo, project and quota command sources between fjo and gea ([e0dcc61](https://github.com/perfectra1n/fjo/commit/e0dcc617f9abf2f8d9028bff73a03748999f127f))
* **core:** compile forge-core and forge-raw once per forge from one source ([e5f5a6f](https://github.com/perfectra1n/fjo/commit/e5f5a6f331b82cc07f2243ab03cf20b0384664cf))
* **itest:** build fjo-itest and gea-itest from one source tree ([3843583](https://github.com/perfectra1n/fjo/commit/3843583987d6704b1bf9c29f5d6f39eb16383b54))
* **itest:** converge the Forgejo and Gitea integration suites into one source ([895359a](https://github.com/perfectra1n/fjo/commit/895359a69bd3239db08d453c173e592385c373dd))
* **spec:** keep what a spec bump edits in per-forge files ([288b651](https://github.com/perfectra1n/fjo/commit/288b651a6d35966c56e044246005c139f84c66c6))
* **xtask:** one generator source for both forges ([21be096](https://github.com/perfectra1n/fjo/commit/21be096d972acc4d639af3e1ac9e77873c79822f))


### Documentation

* correct paths, versions and coverage numbers left stale ([3dafbe3](https://github.com/perfectra1n/fjo/commit/3dafbe31eec7761a12dbe64008627a43ff70e245))
* describe the single source tree both tools are built from ([7252da1](https://github.com/perfectra1n/fjo/commit/7252da17414de653360f58ac1b6dea895ca3b88d))
* name the vendored spec versions; drop a duplicated crate keyword ([bdad7c5](https://github.com/perfectra1n/fjo/commit/bdad7c550ace1eaaafad4286585948c7d5ffd801))
* **spec:** point the live-coverage lists at the moved generator and harness ([2c8ce8f](https://github.com/perfectra1n/fjo/commit/2c8ce8f234e04eed106924cc231d6a56a1e7bfbe))


### Miscellaneous Chores

* **codegen:** regenerate headers for the moved spec and generator ([10a8227](https://github.com/perfectra1n/fjo/commit/10a8227d08d19c9884db6a7513974c246b921cb2))
* **spec:** bump vendored Forgejo spec to v17.0.2 (no API change) ([9375347](https://github.com/perfectra1n/fjo/commit/937534789fb818c10b5327b4547c532bbbc821fd))
* **spec:** bump vendored Forgejo spec to v17.0.2 (no API change) ([3891a4f](https://github.com/perfectra1n/fjo/commit/3891a4f41b1f0219049fdcd81d8cb8ba4058f021))

## [0.3.2](https://github.com/perfectra1n/fjo/compare/v0.3.1...v0.3.2) (2026-11-27)


### Bug Fixes

* **deps:** update url to 2.5.9 (RUSTSEC-2026-0592) ([d3d254c](https://github.com/perfectra1n/fjo/commit/d3d254ce982d7153dabc51330de750b206e2b3df))
* **install:** resolve fjo's newest release, not the repository's ([7bb888d](https://github.com/perfectra1n/fjo/commit/7bb888db2ae0ee7c205afdad88573620091347d3))
* **install:** stop when the release listing fails, under bash as well as sh ([084480a](https://github.com/perfectra1n/fjo/commit/084480a1d36f2eca33b0bbc5093a8a35ce856482))


### Documentation

* document gea's new home ([2c22bff](https://github.com/perfectra1n/fjo/commit/2c22bff8108a1177a8cba3a8432343752f30d431))


### Continuous Integration

* **release:** correct gea's image labels and latest tag; drop an unread config key ([1708515](https://github.com/perfectra1n/fjo/commit/1708515ef315d3de6dbaa2c736436600db1e8aac))
* **release:** manage fjo and gea as separate release-please components ([b58dfe0](https://github.com/perfectra1n/fjo/commit/b58dfe084e25f62785841891238ea2b610d2272a))
* run gea's pipelines from the fjo repository, scoped to gea/** ([6049b30](https://github.com/perfectra1n/fjo/commit/6049b301dd8c95a249184900ace4f54f4deaed4e))


### Miscellaneous Chores

* import gea (Gitea CLI) into this repository as a nested workspace ([570a7fa](https://github.com/perfectra1n/fjo/commit/570a7fa1ed95dd423bdabc52ef6fe99f9a36b0ca))
* **release:** gea 0.2.3 ([136b9ca](https://github.com/perfectra1n/fjo/commit/136b9ca9cc7089aec7cf3c1c94756456cd11fa58))
* **release:** gea 0.2.3 ([b4e2704](https://github.com/perfectra1n/fjo/commit/b4e2704feb8747492eb1bd21a8fef16199aa6b96))

## [0.3.1](https://github.com/perfectra1n/fjo/compare/v0.3.0...v0.3.1) (2026-11-10)


### Features

* **ci:** add `fjo ci rerun` and `fjo run rerun` on Forgejo 17's routes ([e9d09ba](https://github.com/perfectra1n/fjo/commit/e9d09bad8243f3ed4b006e31b5b7c332aa61d424))


### Bug Fixes

* **ci,team:** address review of the rerun and units_map changes ([7831660](https://github.com/perfectra1n/fjo/commit/78316600bca6e022d266021b5f318d73fcc288e1))
* **codegen:** generate untyped properties as free-form JSON ([4542d36](https://github.com/perfectra1n/fjo/commit/4542d3677bdcafc43abe8b8e5559fe01ab107cd1))
* **team:** make `team edit --unit` and `--permission` take effect ([8ec9c37](https://github.com/perfectra1n/fjo/commit/8ec9c3763683c4880e56649251dcf8f78dd68e42))
* **user:** let `user token create` create a token ([0d4821f](https://github.com/perfectra1n/fjo/commit/0d4821fbb849d18a659af268e5e5acc7d64b9b8c))
* **webhook:** stop reading the deprecated Hook.config, and keep Slack settings through an edit ([85aeba6](https://github.com/perfectra1n/fjo/commit/85aeba654c69f88441af99265e0359168351483a))


### Documentation

* coverage is complete on both planes ([b2fa320](https://github.com/perfectra1n/fjo/commit/b2fa320820377b5724e090d6058d7b98ab77e88b))

## [0.3.0](https://github.com/perfectra1n/fjo/compare/v0.2.6...v0.3.0) (2026-11-09)


### ⚠ BREAKING CHANGES

* **spec:** fjo now speaks the Forgejo 17 API. `fjo project create` sends Forgejo 17's form and no longer creates boards correctly against Forgejo 16. The published forgejo-client changes too: compare_diff takes a RepoCompareDiffQuery, CreateUserOption.email is an Option, and the five header-only routes return their models instead of `()`.

### Features

* **pr:** inline review threads, replies, resolution and line comments ([76c155e](https://github.com/perfectra1n/fjo/commit/76c155e5eebfcce9112dc378c219b6b5da3819a3))
* **pr:** inline review threads, replies, resolution and line comments ([017ca1d](https://github.com/perfectra1n/fjo/commit/017ca1d78bb0dcd4a273d009eaf01a6738dd43d3))
* **spec:** finish the Forgejo 17.0.1 bump ([b4f2966](https://github.com/perfectra1n/fjo/commit/b4f2966cf10d7590beaab5af75000b0f263e3a44))
* **spec:** update Forgejo API spec to v17.0.1 ([6d2f67d](https://github.com/perfectra1n/fjo/commit/6d2f67d4e33835725bd82258d8af2a2ba0eed689))


### Bug Fixes

* **deps:** clear this week's cargo-deny findings ([8c2c41c](https://github.com/perfectra1n/fjo/commit/8c2c41c9f681797171c46a632cb07f611b794743))
* **deps:** clear this week's RustSec advisories ([cd716fe](https://github.com/perfectra1n/fjo/commit/cd716fe5f34d5663e92338d5e6dbbdecd78fec9d))
* **raw:** send integer-list body fields as JSON numbers ([5810d85](https://github.com/perfectra1n/fjo/commit/5810d8525d3097654672145a359628015bf5d7cb))
* **raw:** send integer-list body fields as JSON numbers ([01d04a5](https://github.com/perfectra1n/fjo/commit/01d04a50fd482ec02ed68d4290af5b50dbe17453))
* **release:** make --version report the release version ([3ff3993](https://github.com/perfectra1n/fjo/commit/3ff399349d69056d9b5f1d8bf0d8fef36aa13b6c))
* **release:** make --version report the release version ([d81e51b](https://github.com/perfectra1n/fjo/commit/d81e51b7dfee4c6de0790a4f43c450daeadcb302))


### Code Refactoring

* **pr:** take the pull request as the positional on reply, resolve and unresolve ([8fc0de2](https://github.com/perfectra1n/fjo/commit/8fc0de2fb2f532dd4f26817b1a1712fb79408a75))


### Tests

* **itest:** compare the server version with the pinned image ([25738b6](https://github.com/perfectra1n/fjo/commit/25738b679887e677c7c8b30e9d45652599f0536a))
* **itest:** create a raw issue with label ids against a live Forgejo ([2ee8f23](https://github.com/perfectra1n/fjo/commit/2ee8f232120cdc460dddcbf4f9a425eb7701ed93))

## [0.2.6](https://github.com/perfectra1n/fjo/compare/v0.2.5...v0.2.6) (2026-10-10)


### Features

* **ci:** fjo ci group, run/job refs across fjo run, pr checks summary and next hints ([77b5772](https://github.com/perfectra1n/fjo/commit/77b5772a63bd1aa5e96957103a072eba7d949fdc))


### Bug Fixes

* **pr:** anchor `pr create --fill` to the server's base commit ([a0a9044](https://github.com/perfectra1n/fjo/commit/a0a9044788ac546be561e7488e20b40bd40cb3f6))
* **pr:** anchor `pr create --fill` to the server's base commit ([edb0d45](https://github.com/perfectra1n/fjo/commit/edb0d459b728067578718143c589ad9f519c6853)), closes [#30](https://github.com/perfectra1n/fjo/issues/30)


### Documentation

* fjo ci in the README, gh-differences and the exit-code table ([f7450f4](https://github.com/perfectra1n/fjo/commit/f7450f4841bfd6ffac8abee2bffc1220b3f029ca))
* **spec:** CI porcelain design, ported from gea with measured Forgejo divergences ([6a9fd8e](https://github.com/perfectra1n/fjo/commit/6a9fd8eb871a2c91bf995e1fedf6dfd3ef0ee196))


### Tests

* **ci:** live fjo ci/run/pr checks tests against a real forgejo-runner ([4846837](https://github.com/perfectra1n/fjo/commit/4846837492da7e8f446620dfcb7804085ae0b80c))


### Continuous Integration

* **budget:** check the release profile directly and size the budget for step changes ([d24e8d9](https://github.com/perfectra1n/fjo/commit/d24e8d995e3cc34114bca566824c92021520b5ea))


### Miscellaneous Chores

* **deps:** bump yanked yoke-derive 0.8.3 to 0.8.4 ([9ea2daf](https://github.com/perfectra1n/fjo/commit/9ea2daf31a072559a407d170c45c479009d8c964))

## [0.2.5](https://github.com/perfectra1n/fjo/compare/v0.2.4...v0.2.5) (2026-09-22)


### Features

* **auth,project:** report the web session in auth status; column edit and move ([bc806e6](https://github.com/perfectra1n/fjo/commit/bc806e6cc64a82263943e9b34a8b6c313b4f5467))
* **auth:** export and import a web session, for reuse in CI ([c5306fc](https://github.com/perfectra1n/fjo/commit/c5306fc5ffa4172f9e484e6d879ef392f0a91596))
* **auth:** fjo auth login --with-password, the sign-in that yields a session ([8bbf001](https://github.com/perfectra1n/fjo/commit/8bbf001ac19d33c9b410605710037199f672fb6b))
* layer 0 — a web session for the routes Forgejo has no API for, and fjo project ([62bd526](https://github.com/perfectra1n/fjo/commit/62bd526bd114fd3a786ac3a23cff74558bfdfdbc))
* **project:** read a Forgejo board out of the page it renders ([aad93a3](https://github.com/perfectra1n/fjo/commit/aad93a323e527cc321553823d3b316c6da4fdcb3))
* **project:** wire up the fjo project command group ([ee2a345](https://github.com/perfectra1n/fjo/commit/ee2a3454efc70becf0db6597c96537041a4b6fe6))
* **web:** a cookie-authenticated session for Forgejo's web-only routes ([b00d371](https://github.com/perfectra1n/fjo/commit/b00d371f1373a1aa59c0c811cc31a5bba94849cc))
* **web:** fjo web, the layer-0 escape hatch ([4e268c0](https://github.com/perfectra1n/fjo/commit/4e268c06187ef7ff09036ff56d475dee09502d9c))


### Bug Fixes

* **web:** take the session issued AFTER regeneration, not before it ([34237c1](https://github.com/perfectra1n/fjo/commit/34237c1d4da96cf3677be1bd4b7ef19ead97c5a8))


### Documentation

* **web:** design layer 0, a cookie-authenticated web session and fjo project ([06bed4c](https://github.com/perfectra1n/fjo/commit/06bed4c452d994c76eb2675694b1310deb2e6af8))
* **web:** document layer 0, and correct two facts live testing disproved ([cd65bed](https://github.com/perfectra1n/fjo/commit/cd65bedb7b3e019687e43bad01c2d5630d70725e))
* **web:** specify auth export/import for reusing a session in CI ([f64ad87](https://github.com/perfectra1n/fjo/commit/f64ad872fb447c74a29b20061c85f02fe2723c52))


### Tests

* **project:** drive every new leaf live, and refuse deleting the default column ([d654622](https://github.com/perfectra1n/fjo/commit/d654622fbad4bbdcc46fa6bfb5ecc9f481d3c805))
* **web:** pin the CI path, that an exported session survives the env var ([7588c38](https://github.com/perfectra1n/fjo/commit/7588c38ec584350fb7f538c94cfc842b2726368f))

## [0.2.4](https://github.com/perfectra1n/fjo/compare/v0.2.3...v0.2.4) (2026-09-19)


### Bug Fixes

* **dist:** run mise task bodies under bash, and dry-run the release path in CI ([436d213](https://github.com/perfectra1n/fjo/commit/436d21335b1a3911d61d4427e781c4f763b3e3a4))
* **dist:** run mise task bodies under bash, and dry-run the release path in CI ([24635e8](https://github.com/perfectra1n/fjo/commit/24635e884825b0f064aa938b226576544913c73a))

## [0.2.3](https://github.com/perfectra1n/fjo/compare/v0.2.2...v0.2.3) (2026-09-19)


### Features

* **dist:** ship musl artifacts, install scripts, and a GHCR image ([e80bb84](https://github.com/perfectra1n/fjo/commit/e80bb8434b377bb6966a8e6ae040c8348b690d09))
* **dist:** ship musl artifacts, install scripts, and a GHCR image ([743e9bd](https://github.com/perfectra1n/fjo/commit/743e9bd9066a0f86af57cd10b2579eb5f7da7964))


### Bug Fixes

* **core:** resolve the host from the checkout's remotes, not `active` ([ae6b71c](https://github.com/perfectra1n/fjo/commit/ae6b71ce22d2b61ec1096a58d0bc3a446b62367f))
* decide the host from the repository, not from `active` ([44ee20e](https://github.com/perfectra1n/fjo/commit/44ee20e86cec20a4cec9501dd3e25c92fef8562b))
* **fjo:** build the client for the host the repository resolved to ([32845ed](https://github.com/perfectra1n/fjo/commit/32845ede8a26c38874d231937468d1d90e092aaa))


### Documentation

* say which server a command talks to, and why ([a2c6c20](https://github.com/perfectra1n/fjo/commit/a2c6c20fce906fa81e710347a54faf1737ef3817))

## [0.2.2](https://github.com/perfectra1n/fjo/compare/v0.2.1...v0.2.2) (2026-09-19)


### Features

* **ci:** say whether spec drift is released or only on forgejo main ([048217b](https://github.com/perfectra1n/fjo/commit/048217b1301297efa37f1eb9af2c462da96874a9))
* **ci:** say whether spec drift is released or only on forgejo main ([10b1c43](https://github.com/perfectra1n/fjo/commit/10b1c43b7d5b9eaf53d6fb4a3464115a249a6400)), closes [#16](https://github.com/perfectra1n/fjo/issues/16)
* **config:** add the oauth_client_id preference ([51096f2](https://github.com/perfectra1n/fjo/commit/51096f27f3e0f26ad32565d159815fb14bac8a93))
* **core:** add Auth::Bearer for OAuth2 access tokens ([52c4d62](https://github.com/perfectra1n/fjo/commit/52c4d62a784e5fb26d3331890c5f52af41de5d3e))
* **core:** add URL-safe unpadded base64 ([5a21362](https://github.com/perfectra1n/fjo/commit/5a2136287646e8f4b3a6e564023f3d36e0162ff2))
* **core:** OAuth error taxonomy ([e7ce6a8](https://github.com/perfectra1n/fjo/commit/e7ce6a805cc6aec087d080c315c37e1e65ebddbd))
* **core:** OAuth2 PKCE, discovery and the token exchange ([92526a2](https://github.com/perfectra1n/fjo/commit/92526a267ca435fb50144f76357ebdc70ca47363))
* **core:** POST form requests on the instance web root ([fd63069](https://github.com/perfectra1n/fjo/commit/fd630699b997b8ba8a699605d74143dcad7165ba))
* **core:** redact OAuth codes and refresh tokens from traces ([98db522](https://github.com/perfectra1n/fjo/commit/98db522fe97caf4e285c2d91a8053cbc805e67ad))
* **core:** store OAuth2 credentials as one versioned document ([4598fdf](https://github.com/perfectra1n/fjo/commit/4598fdf68cda8c2e1e2e34a4e40c2b128bb730cf))
* **fjo:** fjo auth login --web ([fe27c1f](https://github.com/perfectra1n/fjo/commit/fe27c1fb53104c4441b680dd49435e94d63cb972))
* **fjo:** loopback listener for the OAuth redirect ([9c5d046](https://github.com/perfectra1n/fjo/commit/9c5d0465ef961a380fb49acffaa904fe36b064bc))
* **fjo:** refresh an expiring OAuth session before each command ([f8a721e](https://github.com/perfectra1n/fjo/commit/f8a721ebe29a6dbce4edea9a782f600909692483))
* **fjo:** report OAuth sessions in auth status and auth token ([25500e9](https://github.com/perfectra1n/fjo/commit/25500e973a5af28d9b4339e2d2072ca28e416162))
* log in through the browser with Forgejo's OAuth2 provider ([8a5883c](https://github.com/perfectra1n/fjo/commit/8a5883c2cbf858223b8ee88e5e9aca86ea0abfdd))
* **xtask:** let spec-diff compare any two refs, not just against vendored ([2268c3c](https://github.com/perfectra1n/fjo/commit/2268c3c12883775709770637aa641bda82771c71))


### Bug Fixes

* **coverage:** name the lock file plainly in the unknown-id error ([dab7ab0](https://github.com/perfectra1n/fjo/commit/dab7ab07bffbbef8fa3651efde1ce8dc1fef573d))
* **coverage:** start coverage-check from an empty journal directory ([62703fc](https://github.com/perfectra1n/fjo/commit/62703fc68b952204d69abd471eb58815ecadf448))
* **fjo:** refresh before handing git a credential ([b5fb772](https://github.com/perfectra1n/fjo/commit/b5fb772dbd7a0bdee4c9487cc3a5199c0c4a5c22))
* **itest:** bound the integration suite's wall clock ([92db776](https://github.com/perfectra1n/fjo/commit/92db7766311098df034c08de8085d3a6c22ba086))


### Code Refactoring

* **fjo:** open a URL without a Runtime ([d4944d6](https://github.com/perfectra1n/fjo/commit/d4944d63728d48d2c3bbd1965c203767d86c01b8))


### Documentation

* **coverage:** document the coverage ratchet and wire it into CI ([e0b7a2b](https://github.com/perfectra1n/fjo/commit/e0b7a2b0794de6fff57a3684dcd197c13f305f9c))
* **coverage:** replace the coverage prose with measured numbers ([c1c8460](https://github.com/perfectra1n/fjo/commit/c1c8460179bd328e80669881e00230692ef63407))
* unwrap the OAuth prose to match the rest ([af1b1ea](https://github.com/perfectra1n/fjo/commit/af1b1ea56330f20bc27582e1cce7a4727b63c48d))
* unwrap the prose and stop claiming the commands are untested ([9d13392](https://github.com/perfectra1n/fjo/commit/9d133922c714c4a3e0c1e6927a9d6b37796f216c))


### Tests

* **coverage:** check every generated request against its own metadata ([fad675c](https://github.com/perfectra1n/fjo/commit/fad675cfa3ad692456ac30b157cfb648d53b0228))
* **coverage:** record which commands the suites actually drove ([38acb1d](https://github.com/perfectra1n/fjo/commit/38acb1d0d354cbbec42233c31d81c2466e6aa36e))
* **itest:** drive every command group against a real Forgejo ([9cb1df0](https://github.com/perfectra1n/fjo/commit/9cb1df0f84780ae3ce312b7d5a505af20057b23b))
* **itest:** drive the local commands live and declare what the old suites drove ([0f137b4](https://github.com/perfectra1n/fjo/commit/0f137b459962c0da4799348904260d81af169135))
* **itest:** drive the whole OAuth login, consent click included ([cbff857](https://github.com/perfectra1n/fjo/commit/cbff857ada2824cabf2236fe16b043bd8f483700))
* **itest:** enable federation so the ActivityPub routes reach a handler ([11c35db](https://github.com/perfectra1n/fjo/commit/11c35dbd1549c33ea230c29abbbb05b11676b992))
* **itest:** give federation its own instance instead of the shared one ([40f4d10](https://github.com/perfectra1n/fjo/commit/40f4d1009962114a30ff824f7e6a7cb6555f9f16))
* **itest:** let a migration name this instance as its source ([028b6ff](https://github.com/perfectra1n/fjo/commit/028b6ff25c022f0e0bbd5d4dd84fbbf7e08ca903))
* **itest:** measure Forgejo's OAuth2 provider, and record what cannot be ([a4197bc](https://github.com/perfectra1n/fjo/commit/a4197bccf8ad2b23a55ea768a73a2e17241680ac))
* **itest:** stop the harness hiding forty-seven operations behind config ([cbe2134](https://github.com/perfectra1n/fjo/commit/cbe2134db70e8874a90f1258a18cc539c4932888))


### Miscellaneous Chores

* **spec:** bump vendored Forgejo spec to v16.0.5 (no API change) ([272f697](https://github.com/perfectra1n/fjo/commit/272f69743ac69b7bfc9bea06b77ee471c7d2eaed))
* **spec:** bump vendored Forgejo spec to v16.0.5 (no API change) ([90f7d9e](https://github.com/perfectra1n/fjo/commit/90f7d9eb9ec1494559f88e2facc281d6c1367c54))

## [0.2.1](https://github.com/perfectra1n/fjo/compare/v0.2.0...v0.2.1) (2026-09-16)


### Features

* **ci:** watch upstream Forgejo's spec and open bump PRs on drift ([bfb6a34](https://github.com/perfectra1n/fjo/commit/bfb6a3432a1fda5fa2f3fd92f4d3f5fcc711c896))
* **deps:** update rust (1.95.0 → 1.98.1) ([1ef2004](https://github.com/perfectra1n/fjo/commit/1ef200458aa47bc696e896964fd554c25ca44dbb))
* **xtask:** add spec-diff, a semantic report of upstream spec drift ([efb40de](https://github.com/perfectra1n/fjo/commit/efb40de329ce4666fb3f9694aad4689471e6666d))


### Bug Fixes

* **clippy:** drop redundant borrows flagged by rust 1.98 ([0705864](https://github.com/perfectra1n/fjo/commit/0705864ca00cf83e7bab69eb7b9b90e3a1042b06))
* **rust:** update crate clap (4.6.6 → 4.6.7) ([fdd3154](https://github.com/perfectra1n/fjo/commit/fdd3154749892de57aa7fe0b035e2068da3a8e74))
* **rust:** update crate clap_complete (4.6.9 → 4.6.11) ([d4e6dbc](https://github.com/perfectra1n/fjo/commit/d4e6dbca92c9cddd73856867e57edaeb1748c8c1))


### Documentation

* point toolchain comments at the 1.98.1 pin ([1fde351](https://github.com/perfectra1n/fjo/commit/1fde351ffdc7c51ab209fc090bc9355a5962043c))


### Miscellaneous Chores

* **github-action:** update github-actions ([c208eda](https://github.com/perfectra1n/fjo/commit/c208eda7d1af5f6e6385347daccd19296fff0b9a))
* land the open Renovate bumps and add upstream spec-drift automation ([ea200a0](https://github.com/perfectra1n/fjo/commit/ea200a0c1a23082c9151ee921955826a0657afa8))
* **rust:** lock file maintenance crate (cargo) ([b75c235](https://github.com/perfectra1n/fjo/commit/b75c2356d43dbd66124030bc66385c415dd9ffc1))

## [0.2.0](https://github.com/perfectra1n/fjo/compare/v0.1.0...v0.2.0) (2026-09-16)


### ⚠ BREAKING CHANGES

* four pieces of persisted user state move with no migration path, so an existing install will appear logged out and will lose its default-repo resolution until reconfigured.

### Features

* **api:** trim down API calls to Forgejo as much as possible ([06c2f08](https://github.com/perfectra1n/fjo/commit/06c2f0861f2df0a5974a741bcf46572af12564f1))
* **ci:** cut releases with release-please ([d881210](https://github.com/perfectra1n/fjo/commit/d8812106d4819a94f1e1ce9d9ad8d0883a0b0110))
* **license:** add license ([3f33bef](https://github.com/perfectra1n/fjo/commit/3f33bef74ee0eb3f76e82b5c5063eaad34e0a97e))
* **renovate:** implement renovate config ([60c41de](https://github.com/perfectra1n/fjo/commit/60c41dea26d103457b8b43b45bbcf693ee71ab9d))


### Bug Fixes

* **docstring:** update docstring to make cargo happy ([12fa9f1](https://github.com/perfectra1n/fjo/commit/12fa9f1dd9d68de344ec51785f11220cec5b179d))


### Code Refactoring

* rename fcli to fjo ([ef33082](https://github.com/perfectra1n/fjo/commit/ef33082e1eba55f9f2d9919509d9baa600348d9d))
