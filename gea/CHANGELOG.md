# Changelog

## [0.2.4](https://github.com/perfectra1n/fjo/compare/gea-v0.2.3...gea-v0.2.4) (2026-11-29)


### Features

* **spec:** update Gitea API spec to v28.4.0 ([a4dca9e](https://github.com/perfectra1n/fjo/commit/a4dca9ea6df1de9d97881a023a32637068b5d2a6))
* **spec:** update Gitea API spec to v28.4.0 ([dac0125](https://github.com/perfectra1n/fjo/commit/dac012546076d81eca62af42a21df16dac100862))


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
* **gea:** verify loader counts against Gitea v28.4.0 ([5b6dd31](https://github.com/perfectra1n/fjo/commit/5b6dd315204e2c2096bbc3b1bd61d84b161731ea))
* **release:** 0.3.2 ([5c4667f](https://github.com/perfectra1n/fjo/commit/5c4667f42dd0f62cbc28ab80a229ccf168fac736))
* **release:** 0.3.2 ([22664b7](https://github.com/perfectra1n/fjo/commit/22664b7c5a73c1578c75582b39cf0aace62e8a25))
* **spec:** bump vendored Forgejo spec to v17.0.2 (no API change) ([9375347](https://github.com/perfectra1n/fjo/commit/937534789fb818c10b5327b4547c532bbbc821fd))
* **spec:** bump vendored Forgejo spec to v17.0.2 (no API change) ([3891a4f](https://github.com/perfectra1n/fjo/commit/3891a4f41b1f0219049fdcd81d8cb8ba4058f021))

## [0.2.3](https://github.com/perfectra1n/fjo/compare/gea-v0.2.2...gea-v0.2.3) (2026-11-27)


### Bug Fixes

* **gea:** install from the fjo repository, falling back to the old one for &lt;= v0.2.2 ([6ce0ee4](https://github.com/perfectra1n/fjo/commit/6ce0ee42e03dea13869857e74461010bb3db3bfa))
* **gea:** never fall back to an old version when the release listing fails ([5d9c745](https://github.com/perfectra1n/fjo/commit/5d9c745b7abf3ce4699d91ab229e26b5d3538e8f))
* **gea:** update url to 2.5.9 (RUSTSEC-2026-0592) ([dfd5e45](https://github.com/perfectra1n/fjo/commit/dfd5e45730325e5f8616209a7b8722aeab2897a8))


### Documentation

* document gea's new home ([2c22bff](https://github.com/perfectra1n/fjo/commit/2c22bff8108a1177a8cba3a8432343752f30d431))


### Continuous Integration

* **release:** manage fjo and gea as separate release-please components ([b58dfe0](https://github.com/perfectra1n/fjo/commit/b58dfe084e25f62785841891238ea2b610d2272a))
* run gea's pipelines from the fjo repository, scoped to gea/** ([6049b30](https://github.com/perfectra1n/fjo/commit/6049b301dd8c95a249184900ace4f54f4deaed4e))


### Miscellaneous Chores

* drop gea's per-repo CI and release config (root owns them) ([c3a57bc](https://github.com/perfectra1n/fjo/commit/c3a57bcd8d40fa7510a11e1ffce3774db0f5c283))
* import gea (Gitea CLI) into this repository as a nested workspace ([570a7fa](https://github.com/perfectra1n/fjo/commit/570a7fa1ed95dd423bdabc52ef6fe99f9a36b0ca))
* import gea (Gitea CLI) with full history into gea/ ([009d684](https://github.com/perfectra1n/fjo/commit/009d684f3142c681b11587cf5c44d9c30219e94e))

## [0.2.2](https://github.com/perfectra1n/gea/compare/v0.2.1...v0.2.2) (2026-11-10)


### Bug Fixes

* **codegen:** generate untyped properties as free-form JSON ([91469e1](https://github.com/perfectra1n/gea/commit/91469e126509ab8e47cd08a00597e8031b89ed17))


### Tests

* **itest:** compare the server version with the pinned image ([23eaced](https://github.com/perfectra1n/gea/commit/23eaced662592fd83e07a10df4adff24096f5d35))

## [0.2.1](https://github.com/perfectra1n/gea/compare/v0.2.0...v0.2.1) (2026-11-09)


### Features

* **pr:** inline review threads, replies, resolution and line comments ([43571d7](https://github.com/perfectra1n/gea/commit/43571d78e5b8bb54df49bffe8541b1a0a690ba47))
* **pr:** inline review threads, replies, resolution and line comments ([869cb7d](https://github.com/perfectra1n/gea/commit/869cb7d347518a6884d0b0ba3ee0b10c1a0886fc))
* **spec:** update Gitea API spec to v28.2.0 ([aeabbbf](https://github.com/perfectra1n/gea/commit/aeabbbf1567c4a1a5b899e44a51b72e43396babd))
* **spec:** update Gitea API spec to v28.3.0 ([b7e532a](https://github.com/perfectra1n/gea/commit/b7e532a7a5e1435f83eff5df60cae7edb238b131))


### Bug Fixes

* **deps:** clear this week's cargo-deny findings ([7330224](https://github.com/perfectra1n/gea/commit/7330224d0495ee2e64d2a2da68ae0bb6bb68ef79))
* **deps:** clear this week's RustSec advisories ([7667a96](https://github.com/perfectra1n/gea/commit/7667a964c733c5b36d5e63c31f3945e80673d0cd))


### Code Refactoring

* **pr:** take the pull request as the positional on reply, resolve and unresolve ([b2e7c4e](https://github.com/perfectra1n/gea/commit/b2e7c4e2814b6125c068f6798b2816b9a17a8630))


### Miscellaneous Chores

* **spec:** verify the loader counts against Gitea v28.3.0 ([85c0284](https://github.com/perfectra1n/gea/commit/85c0284e8bd0e6e2b195aafc1ee24ac88ffdaa0b))

## [0.2.0](https://github.com/perfectra1n/gea/compare/v0.1.2...v0.2.0) (2026-10-12)


### ⚠ BREAKING CHANGES

* **spec:** gitea-model drops the NodeInfo* types, which Gitea 28 removed; `ValueTy` gains a variant; gea now speaks the Gitea 28 API.

### Features

* **project:** drive boards through Gitea 28's REST projects API ([df7fe28](https://github.com/perfectra1n/gea/commit/df7fe2842318e721ae1e6798bd9e3f84f4f533ce))
* **project:** drive boards through Gitea 28's REST projects API ([15f8f60](https://github.com/perfectra1n/gea/commit/15f8f606965d139d1e9bc8ff3ea304acdf0df1a1))
* **spec:** target Gitea 28.1.0 ([fc1c4cb](https://github.com/perfectra1n/gea/commit/fc1c4cbf95c770c7dddbdf7233578f208d70bb6e))


### Bug Fixes

* **release:** make --version report the release version ([b05ce10](https://github.com/perfectra1n/gea/commit/b05ce101d6eb32c835b1023cfd643e70ba7f0cea))
* **release:** make --version report the release version ([03131db](https://github.com/perfectra1n/gea/commit/03131db3e4a6e94475934c501e253b77d1d49e30))


### Tests

* **itest:** run the avatar test as an account of its own ([3607d04](https://github.com/perfectra1n/gea/commit/3607d04a3ed6fb92747f6b41d56e3f599df0b13a))
* **itest:** run the avatar test as an account of its own ([392ea0d](https://github.com/perfectra1n/gea/commit/392ea0d6014d248b9451123efcde8dc85f1f9b25))

## [0.1.2](https://github.com/perfectra1n/gea/compare/v0.1.1...v0.1.2) (2026-10-10)


### Features

* **ci:** core run/job/target resolution, CiFailed/CiPending, and a real runner for live tests ([61de034](https://github.com/perfectra1n/gea/commit/61de034adad226c9396298becc8c6b4a07cc9a07))
* **ci:** gea ci group, run/job refs across gea run, pr checks summary + next hints ([ba40b50](https://github.com/perfectra1n/gea/commit/ba40b505f14766ffad4cf2c978cc45c1a8770b53))


### Bug Fixes

* **ci:** address code review on the CI porcelain ([b5532bc](https://github.com/perfectra1n/gea/commit/b5532bcdae9ed0b79749b2189a9ae9ef136a5a4d))
* **pr:** anchor `pr create --fill` to the server's base commit ([40d7de8](https://github.com/perfectra1n/gea/commit/40d7de893331e95bda5a9ad8645395cb802b8e3e))
* **pr:** anchor `pr create --fill` to the server's base commit ([ebc4a96](https://github.com/perfectra1n/gea/commit/ebc4a96d39c56e3177ac282953a38d3fbdd9e16d)), closes [#2](https://github.com/perfectra1n/gea/issues/2)
* **xtask:** read Gitea 28's relocated swagger spec ([44ec066](https://github.com/perfectra1n/gea/commit/44ec066ef9264d6dda5d4c353f1e09fd2430e371))
* **xtask:** read Gitea 28's relocated swagger spec (spec-drift 404) ([afa6bf4](https://github.com/perfectra1n/gea/commit/afa6bf461a60faaeb8ae88680306377b82326cb6))


### Documentation

* **spec:** CI porcelain design — gea ci, flexible run/job refs, pr checks hints ([66b7182](https://github.com/perfectra1n/gea/commit/66b71829542aaa320e1b2bbdb2dba4196ea67079))


### Tests

* **ci:** live end-to-end gea ci/run/pr checks tests against a real runner ([5de31f2](https://github.com/perfectra1n/gea/commit/5de31f2d3df7c19373fcee78dad6386f33438fef))


### Continuous Integration

* **budget:** check the release profile directly and size the budget for step changes ([166b888](https://github.com/perfectra1n/gea/commit/166b888d33bddd19b2f73992b4810160def83426))


### Miscellaneous Chores

* **deps:** bump yanked yoke-derive 0.8.3 to 0.8.4 ([e2a679e](https://github.com/perfectra1n/gea/commit/e2a679eec32f2e1c23c316c7e846ae38cc541716))

## [0.1.1](https://github.com/perfectra1n/gea/compare/v0.1.0...v0.1.1) (2026-09-24)


### Features

* port fjo to Gitea 1.27.3 as gea ([3409f3e](https://github.com/perfectra1n/gea/commit/3409f3e5f5d563ef6819885acf8efa21328dd1a5))

## Changelog
