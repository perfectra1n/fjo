# Changelog

## [0.4.2](https://github.com/perfectra1n/fjo/compare/v0.4.1...v0.4.2) (2026-12-23)


### Continuous Integration

* **spec:** take the highest Forgejo release, not the newest by date ([6e4e5b1](https://github.com/perfectra1n/fjo/commit/6e4e5b1debcfb069b811738fc61385651f6c27ab))

## [0.4.1](https://github.com/perfectra1n/fjo/compare/v0.4.0...v0.4.1) (2026-12-23)


### Bug Fixes

* **auth:** never log in over http to a saved host that moved to https ([6ae2732](https://github.com/perfectra1n/fjo/commit/6ae27329fd06faa8f1af0d18eb736f012e4a7963))
* **auth:** never log in over http to a saved host that moved to https ([9456f9c](https://github.com/perfectra1n/fjo/commit/9456f9c92fb0fc2b4b73b96bbb5e3d6ddee645da))
* **branch,pr:** know a repository by its id under a name it had before ([6412da8](https://github.com/perfectra1n/fjo/commit/6412da8872854a28886d0a0fe87d60f5b60d0975))
* **branch,pr:** know a repository by its id under a name it had before ([3226f1d](https://github.com/perfectra1n/fjo/commit/3226f1db0d1304d8c3baaa9001395117cff54471))
* **branch,pr:** look for pull requests in the whole fork network ([8fa233e](https://github.com/perfectra1n/fjo/commit/8fa233ee798643ebf782cf84703a98a3d37ccd1b))
* **branch,pr:** look for pull requests in the whole fork network ([4603a8a](https://github.com/perfectra1n/fjo/commit/4603a8aa4c16f2f01b632c0dcfd157363fda18d8))
* **branch,pr:** name the pull requests found when another list fails ([5ad4301](https://github.com/perfectra1n/fjo/commit/5ad43018a4317b1788ac91904382b981c4b6b21a))
* **branch,pr:** name the pull requests found when another list fails ([2bba1c7](https://github.com/perfectra1n/fjo/commit/2bba1c7d9e73f3189cab1142bba4a18446b35764))
* never print a password typed in an odd address ([90b5bc9](https://github.com/perfectra1n/fjo/commit/90b5bc9a1019ca4b8cd7febf01ac025fa0b2d267))
* never print a password typed in an odd address ([46ca81d](https://github.com/perfectra1n/fjo/commit/46ca81d655fbbc5bc70212a342fa077d09ce6407))
* **pr,repo:** name the commits that -f drops ([60febb1](https://github.com/perfectra1n/fjo/commit/60febb188a8ac7ae7896a4d29de0df3f308c2f73))
* **pr,repo:** name the commits that -f drops ([bcdf8b8](https://github.com/perfectra1n/fjo/commit/bcdf8b81324e45064885d285a934b79e59245908))
* **pr:** show whose branch a fork's is, and match an AGit topic exactly ([fa0c008](https://github.com/perfectra1n/fjo/commit/fa0c008a732e5d4c6dca28c6bfbce00d742c9c7b))
* **pr:** show whose branch a fork's is, and match an AGit topic exactly ([5f1e103](https://github.com/perfectra1n/fjo/commit/5f1e103c89e9ff6ada2536def903ffb83c40f8a7))

## [0.4.0](https://github.com/perfectra1n/fjo/compare/v0.3.5...v0.4.0) (2026-12-22)


### ⚠ BREAKING CHANGES

* docs/upgrading.md has the whole list

### Features

* **activity:** show what happened around you, a user, an organization, a team or a repository ([7bb4abb](https://github.com/perfectra1n/fjo/commit/7bb4abb844a263b659720081fe7bfe17b153242a))
* add a timeout and an outage rule to the shared polling helpers ([ba81b83](https://github.com/perfectra1n/fjo/commit/ba81b836e3118c7a0b6fcd8a3952f945fbf1a70a))
* add a timeout and an outage rule to the shared polling helpers ([3be6c82](https://github.com/perfectra1n/fjo/commit/3be6c82fbdcf36388319be55b159913be4cb00f1))
* **admin:** list, create and delete another account's access tokens ([7515091](https://github.com/perfectra1n/fjo/commit/7515091f4e9794fca2c868045135a38c5a830a5b))
* **admin:** view and rename accounts, and manage their SSH keys ([9980129](https://github.com/perfectra1n/fjo/commit/9980129c1ec9ba32960a5b3eaef1bace632814cc))
* **alias:** replace only with --clobber and delete several or all ([bc64dc1](https://github.com/perfectra1n/fjo/commit/bc64dc188b8e17e69b53115ba3374c3f63a499d3))
* attachments, due dates, timelines and project boards for issues and pull requests ([682c33e](https://github.com/perfectra1n/fjo/commit/682c33eb508fcf64ec30da2c2730fe790af406de))
* **auth:** log in with an SSH key that signs API requests ([ff8eaaf](https://github.com/perfectra1n/fjo/commit/ff8eaaf6f98b5c6968ef5d28017be508cba169ec))
* **auth:** make an API token from a password at login ([9446d43](https://github.com/perfectra1n/fjo/commit/9446d4301b713a7861153619fb8de84ecda1630d))
* **auth:** set up git for every host, one checkout, or beside other helpers ([c47d493](https://github.com/perfectra1n/fjo/commit/c47d4936b3e8ab9c0a05454a522525068ae306c1))
* **auth:** take connection settings on auth login ([0aef227](https://github.com/perfectra1n/fjo/commit/0aef22778bf620fdea5136d551ea05d176e2485e))
* avatars, profile, email addresses, org rename and account tokens ([a41a251](https://github.com/perfectra1n/fjo/commit/a41a2513d87493bf866eac8ecf213871805ea16f))
* **avatar:** set and remove the avatar of a repository, an organization or yourself ([2d0a0b0](https://github.com/perfectra1n/fjo/commit/2d0a0b0a41ee7707f13071c6c063f22a6321336b))
* backport, clean up, review and merge pull requests ([7bd0c4a](https://github.com/perfectra1n/fjo/commit/7bd0c4a29153d8ae547f52d0c7ee76b8bd53f91e))
* branch, tag and commit commands ([65ef238](https://github.com/perfectra1n/fjo/commit/65ef238af0cdd7eb10e321380de52afa371a3ced))
* **branch:** add fjo branch list, view, create, rename and delete ([fb12615](https://github.com/perfectra1n/fjo/commit/fb1261500fc91eaa7a681f58bd31bc49cd7fbcdb))
* **branch:** add fjo branch protect, unprotect and protection list and view ([581346a](https://github.com/perfectra1n/fjo/commit/581346a54a72f49c6249ed45f536dd25f025e9a3))
* **browse:** open labels, milestones, projects, branches, activity and history, and a commit by its id ([5129b00](https://github.com/perfectra1n/fjo/commit/5129b006620721069142aef0c7c36fa6b30e8cf5))
* **commit:** add commit note view, set and remove ([666b91c](https://github.com/perfectra1n/fjo/commit/666b91c79612cf1efe0d07cb626415dbbade6500))
* **completion:** complete values from the configuration and the instance ([6082d1c](https://github.com/perfectra1n/fjo/commit/6082d1c21179a8b97fe7f95418c48b307a4b4e5e))
* **config:** keep how to reach an instance on its hosts.toml entry ([b8a2f30](https://github.com/perfectra1n/fjo/commit/b8a2f3015e0010e3dd6c30d73579948eb7c48a2a))
* **core:** add a still-pending failure for a wait that ran out ([3ca1a7e](https://github.com/perfectra1n/fjo/commit/3ca1a7e903e81ad9e29903ddef07742d2be5bd8d))
* **core:** send a request to a route beside the API ([cf3b11b](https://github.com/perfectra1n/fjo/commit/cf3b11b1b26765d57f4a0dbfe5648a363a6fce3d))
* **doctor:** add fjo doctor ([0499d17](https://github.com/perfectra1n/fjo/commit/0499d17b520cbbf057885de1ace0acd8e159a43b))
* download artifacts, manage runners, follow workflow runs ([0adf6a9](https://github.com/perfectra1n/fjo/commit/0adf6a901604078aa4fc336cbdae377dbb4824d4))
* fjo doctor, and completion that knows your configuration and instance ([e18f1b9](https://github.com/perfectra1n/fjo/commit/e18f1b98646b77a388e55cdf56172f5b8732a8c9))
* **git:** ask git which branches are in use, and never let a checkout replace a file unasked ([b1e45d2](https://github.com/perfectra1n/fjo/commit/b1e45d265de9a494cb70acc2d2974cb163a29738))
* **http:** let a caller bound how long each of its requests may take ([34553a0](https://github.com/perfectra1n/fjo/commit/34553a0c71c718abd4a92fd9932485475bd15562))
* **issue,pr:** act on several, lock conversations, keep branches in use ([51aa0ce](https://github.com/perfectra1n/fjo/commit/51aa0ce70c59b6dd675850e38ae931e346be341c))
* **issue,pr:** due dates, dependencies and an issue's branch on create and edit ([6077e2d](https://github.com/perfectra1n/fjo/commit/6077e2def90e2696e32482a586295ebf45eae9be))
* **issue,pr:** edit, delete and attach files to comments ([d23a00c](https://github.com/perfectra1n/fjo/commit/d23a00c9d50078e2d7c2883c885374ce220e7002))
* **issue,pr:** list, upload, download, rename and delete attachments ([73d3cc2](https://github.com/perfectra1n/fjo/commit/73d3cc22141370c8d29fa70746718e39f141fbe2))
* **issue,pr:** put an issue on a project board from create and edit ([962aa7f](https://github.com/perfectra1n/fjo/commit/962aa7fa77084d4800f60e686e01f0732c973856))
* **issue,pr:** refuse a list filter on a name nobody has ([1be6248](https://github.com/perfectra1n/fjo/commit/1be624884dde2401725d5c4cac5ffdf54932f938))
* **issue,pr:** show the timeline of an issue or a pull request ([f210ab8](https://github.com/perfectra1n/fjo/commit/f210ab8383eb43d71c9a710573579ccacccc85d2))
* **issue:** list issue templates, and fill in the form of a YAML one ([2e883e9](https://github.com/perfectra1n/fjo/commit/2e883e9b7f2642cbf9122cf3144450d16d45c32f))
* **issue:** more filters on issue list ([1ed8b62](https://github.com/perfectra1n/fjo/commit/1ed8b62167cf7a35b3deb9876436dd0f96f77103))
* **issue:** refer an issue to a commit by its full SHA ([f0794b8](https://github.com/perfectra1n/fjo/commit/f0794b8963bfe382bcf92ddff16157ed1bb218f7))
* label files, latest release by default, editable project boards ([e5dd015](https://github.com/perfectra1n/fjo/commit/e5dd015eae7d288298b2fae5c2fb0b566d5dbaeb))
* **label:** label files, several deletes, search and sort ([a88d4b7](https://github.com/perfectra1n/fjo/commit/a88d4b7d1a34edbe0c7fdb8d94753292c3eba8a8))
* **label:** label files, several deletes, search and sort ([bc25f6d](https://github.com/perfectra1n/fjo/commit/bc25f6dfbb4fab8966db666a4f6ca57993116332))
* **milestone:** show one, and put issues in it and take them out ([8221c17](https://github.com/perfectra1n/fjo/commit/8221c17050f82a24486339d760489417c720f26f))
* **mirror add:** warn about every credential an address can hold, and check the interval as it is typed ([fe3e6ab](https://github.com/perfectra1n/fjo/commit/fe3e6abd9b0be334c297b70de65329d9bf45bf6c))
* more of organizations, teams, keys, webhooks, packages and admin ([a805a23](https://github.com/perfectra1n/fjo/commit/a805a2313f8bcf5a0697cd0dbfba1b4cf5f2c7cb))
* more of status, notifications and search ([fa7425f](https://github.com/perfectra1n/fjo/commit/fa7425fb152e11f45cf00659709ee0cef7e73161))
* **notification:** add view, filters by type and time, and several ids at once ([58bf391](https://github.com/perfectra1n/fjo/commit/58bf391dba37b2ed5b3acc46d860148b08b9275c))
* **notification:** add watch, which prints threads as they arrive or change ([cfe7f4b](https://github.com/perfectra1n/fjo/commit/cfe7f4b4261fbc1d3bdd383f386deec23bc74ed6))
* **org:** add org rename, and say what a checkout still calls by the old name ([b37ed0c](https://github.com/perfectra1n/fjo/commit/b37ed0cbd4c0a23b7bf6e9bf191190f704f7f971))
* **org:** publicize and conceal memberships, and set team access ([e720302](https://github.com/perfectra1n/fjo/commit/e72030279cd4deb836991736960c1c5605eec699))
* **output:** write an open-ended stream one record at a time ([9175eef](https://github.com/perfectra1n/fjo/commit/9175eef56b91a02a3b8fa611ec4dce947a4b42e0))
* **package:** upload, link and list versions, and delete a whole package ([1d339b8](https://github.com/perfectra1n/fjo/commit/1d339b8a90adcc51f82ddd3a088c1add535da178))
* **pr:** add pr backport, which cherry-picks a merged pull request onto other branches ([46b9022](https://github.com/perfectra1n/fjo/commit/46b9022bf50fdd29999e8eefae6293bc958642e3))
* **pr:** add pr clean, which deletes a merged pull request's branches here and on the server ([60860ee](https://github.com/perfectra1n/fjo/commit/60860ee5ecac0e56858e8c3342a4872fc6d89a56))
* **pr:** ask users and teams for a review, let maintainers push, and fill in whole messages ([9506df1](https://github.com/perfectra1n/fjo/commit/9506df116ace39072c9c5a95372ae8763824e77f))
* **pr:** find the pull request a branch was checked out for, and never move work in pr checkout ([c04e1bd](https://github.com/perfectra1n/fjo/commit/c04e1bd4f44558b04627d4f9156daca8194b6d1a))
* **pr:** list the branches of this clone with their pull requests, and filter by milestone, draft and no assignee ([d3f93d4](https://github.com/perfectra1n/fjo/commit/d3f93d49da0bd5fe600d7771f4a42f25dc960580))
* **pr:** list the threads of one review, and print a reply whose thread could not be resolved ([8247cea](https://github.com/perfectra1n/fjo/commit/8247cead692c4c1f6be6d055a82a519fcd86bb30))
* **pr:** list, submit, dismiss and delete reviews, and write one on the diff, from a file or as a draft ([cf25d70](https://github.com/perfectra1n/fjo/commit/cf25d70c48f4a6f19493e8688ff0410059146fdc))
* **pr:** merge the head that was read, say what holds a merge back, and keep a needed branch ([4f65423](https://github.com/perfectra1n/fjo/commit/4f65423b95aca25b0de67eacc6151d4202c816e4))
* **project:** edit boards, take cards off, close several ([29d39d0](https://github.com/perfectra1n/fjo/commit/29d39d074071c4509a4a6f6b7f73f6947c724d08))
* **pr:** pick files out of a diff, and list them with --stat and --name-status ([2a7029c](https://github.com/perfectra1n/fjo/commit/2a7029cde8c27b739a308acab84fe582449c16a6))
* **pr:** update a head branch on the server, pin, unpin and delete pull requests ([ce03488](https://github.com/perfectra1n/fjo/commit/ce03488018031833660393b1a9baaffd73c1d22d))
* **pr:** watch the checks, show the required ones, and judge them as Forgejo does ([144f6c8](https://github.com/perfectra1n/fjo/commit/144f6c8da59042ff678f87e35405adc963358de5))
* **release,issue:** read [a-z] and {a,b} in the -p of a download ([245b7f5](https://github.com/perfectra1n/fjo/commit/245b7f5fb6e4c6ada06104e141c8c97519022566))
* **release:** the latest by default, asset renames, several deletes ([d9719ce](https://github.com/perfectra1n/fjo/commit/d9719cedcd44cc9cb56fd5ab7fb74da67845eead))
* **release:** the latest by default, asset renames, several deletes ([6e4319d](https://github.com/perfectra1n/fjo/commit/6e4319da443991798b8899f6396a18c204db2977))
* **repo clone:** leave a fork's parent out with --no-upstream ([0c404b5](https://github.com/perfectra1n/fjo/commit/0c404b581d15057c2a75d85ad4ba114a067c41b2))
* **repo create:** give a team access, seed a label set, choose what a template copies, and make a template ([326a847](https://github.com/perfectra1n/fjo/commit/326a8476e0234c7f5ae6e4b51137a760c576a031))
* **repo edit:** allow and disallow merge styles, and switch projects and manual-merge detection ([84de2b9](https://github.com/perfectra1n/fjo/commit/84de2b9907dc3c737c998f4970f824c71e208013))
* **repo edit:** change what the units and the mirror of a repository hold ([d0ac486](https://github.com/perfectra1n/fjo/commit/d0ac486a413b9ae3f22bffee83e7c84254e708ac))
* **repo list, search repos:** filter by mirror and visibility, and list what someone starred or watches ([ed17525](https://github.com/perfectra1n/fjo/commit/ed17525b4388d8f61882dc04d361053beeb47ffd))
* **repo list:** pick a repository with --select and act on it ([5b4d8b0](https://github.com/perfectra1n/fjo/commit/5b4d8b011c7eb258eaaabf9ab4861b2751bb85e6))
* **repo:** add repo convert, and repo flag for site administrators ([b798c91](https://github.com/perfectra1n/fjo/commit/b798c9127369e1f1c71c54ddd6f08782590c4453))
* **repo:** choose SSH or HTTPS remotes and name an instance's SSH alias ([b4212b5](https://github.com/perfectra1n/fjo/commit/b4212b5a24aeb68e2a5f9e9482b0c503c636e472))
* **repo:** import a repository with repo migrate ([245e1fc](https://github.com/perfectra1n/fjo/commit/245e1fce6fe165ba0400a22d2146fe262c28d0a2))
* **repo:** list and view the license, .gitignore and label set templates ([a74104b](https://github.com/perfectra1n/fjo/commit/a74104b3ccba3f9cb5a06280e9cc0ce3ce6a339a))
* repository import, activity, templates and more filters ([eed08b8](https://github.com/perfectra1n/fjo/commit/eed08b8bccda6fd51ba3b99841e9fb5d67f2c782))
* **repo:** sync to what the remote has now, and say why a fork cannot be synced ([4cb3b26](https://github.com/perfectra1n/fjo/commit/4cb3b26fd062b1a1dd5b25925727f8f0883308a2))
* **run:** filter runs by branch, user, time and workflow name ([662f8ee](https://github.com/perfectra1n/fjo/commit/662f8ee4363c22e09ded8e70ea8e2ccee4222c4c))
* **runner:** runner list, view, create, delete and token at every scope ([82e3fa1](https://github.com/perfectra1n/fjo/commit/82e3fa1727309127dc3a36842d8191986cd1783e))
* **runner:** take register as another name of create ([6265d7a](https://github.com/perfectra1n/fjo/commit/6265d7a5013947c878a0ab60ca3a6e832ba087af))
* **run:** pick a run when none is given, and print logs as text ([bd01ca6](https://github.com/perfectra1n/fjo/commit/bd01ca6d8ad303601b0fd9b5a143c624f5616874))
* **run:** refuse to cancel a run that has ended, and print the run with --json ([5e9af25](https://github.com/perfectra1n/fjo/commit/5e9af25c5fc526a6ae9623a14926b30d546ca684))
* **run:** run download saves a run's artifacts or its logs ([fe56189](https://github.com/perfectra1n/fjo/commit/fe56189d4ec74dbcbf83a28af1ee498a2772dca0))
* **run:** run logs --follow prints each job's log as it is written ([5f15419](https://github.com/perfectra1n/fjo/commit/5f1541910cb7742e9e5259a345df92aa1f6624ec))
* **run:** run watch --timeout and --expect-head, and ride out an outage ([e9c7b48](https://github.com/perfectra1n/fjo/commit/e9c7b48e1a67ceda9cdd189a91a327ae7adab0d1))
* **runtime:** a runtime that only looks ([c38d969](https://github.com/perfectra1n/fjo/commit/c38d9698b9d52dfbbe96cc35c117e68928b02c76))
* **search:** more filters for issues and pull requests, and refuse unknown names ([4850f4d](https://github.com/perfectra1n/fjo/commit/4850f4df642569d4bcbe76774217391c351a3b9d))
* **secret,variable:** set --env-file sets every NAME=value of a file ([6c1db22](https://github.com/perfectra1n/fjo/commit/6c1db221b9562d15b16a8ff1ca52d4308d730cb1))
* SSH key logins, settings per instance, git setup for every host ([e1aa957](https://github.com/perfectra1n/fjo/commit/e1aa9575749b0147b4792c0ade6341c33598ec2e))
* **status:** add mentions and failing runs, and show the sections that can be read ([cb250a3](https://github.com/perfectra1n/fjo/commit/cb250a3197b2e6be2ae62377c2f30bf48c66eab8))
* **support:** ride out a proxy's 404 in a wait, and honour Retry-After ([c685399](https://github.com/perfectra1n/fjo/commit/c685399244709a50187caf63cdd61a45d15a1306))
* **tag:** add fjo tag, with the rules that protect tags ([67635c6](https://github.com/perfectra1n/fjo/commit/67635c64c969984e802e000dc3105c1392b06743))
* **team:** give each unit its own level, and guard the owners team ([80ab3fa](https://github.com/perfectra1n/fjo/commit/80ab3fa383b8661bb7cf4b5e8f0bac463191fb02))
* **user:** ask whether you star or watch a repository, and list watches ([e2ac33d](https://github.com/perfectra1n/fjo/commit/e2ac33d70e4181e68cc740d55bc439c445f3ae6c))
* **user:** edit your profile, and your and another account's email addresses ([3600935](https://github.com/perfectra1n/fjo/commit/360093504a6cd309eafbe4ee38946c633dd78124))
* **user:** view a key, and prove that a GPG key is yours ([119f977](https://github.com/perfectra1n/fjo/commit/119f9773038aee56f0d3dfb4f37a6a39748d2219))
* **webhook:** keep secrets out of sight, and check the events applied ([eb13f3a](https://github.com/perfectra1n/fjo/commit/eb13f3a6deffc85ed6bfa8a78664c117c93d7747))
* wiki clone, commit notes, issue forms, mirrors, flags and the unit settings of a repository ([ab681d6](https://github.com/perfectra1n/fjo/commit/ab681d6385f2ddbd1969d76f0e48c244d688edf2))
* **wiki:** add wiki clone for the wiki's git repository ([b922c25](https://github.com/perfectra1n/fjo/commit/b922c2510cff03b5f98cb9cc2f448bcc76b8fa51))
* **wiki:** open a page in the browser with view --web ([7e1780e](https://github.com/perfectra1n/fjo/commit/7e1780e78d2b72974965018d49b1494e577b2981))
* **workflow:** name a workflow, answer its inputs, and follow the run it starts ([2cfe985](https://github.com/perfectra1n/fjo/commit/2cfe9853717927d156f919fb0aae14baf463c3f3))


### Bug Fixes

* act on exact names, report what was left undone, and stop on ambiguous servers ([3ede5a3](https://github.com/perfectra1n/fjo/commit/3ede5a31dd1815439482001fd554a39450337417))
* **api:** never quote a new token in the error about its answer ([da7fe6e](https://github.com/perfectra1n/fjo/commit/da7fe6e9c833e03d25eac5a8151965d11cf23ff2))
* **api:** say when a repeated DELETE may have been carried out ([8e27fde](https://github.com/perfectra1n/fjo/commit/8e27fded8060da616d9d40afde02df0f6c1987f8))
* **auth:** advise a failed login only what can be run without one ([ffa6733](https://github.com/perfectra1n/fjo/commit/ffa6733b3bb7b63404419f67df5f6005a5247332))
* **auth:** do not call a redirected sign-in a wrong password ([0125ade](https://github.com/perfectra1n/fjo/commit/0125ade05eff3e9568605eec45765fcf87d8b99d))
* **auth:** forget a replaced token's scopes, and correct what is said of disabled SSH ([8b26d45](https://github.com/perfectra1n/fjo/commit/8b26d4517f9d71eb8c9614a6238caacdc86f0a0c))
* **auth:** give git the token of the account it names ([beff2ae](https://github.com/perfectra1n/fjo/commit/beff2ae69068f24e4efa862ed6b5c766cfa71fb5))
* **auth:** leave no older token behind, and say once what a keyring keeps ([f61ed62](https://github.com/perfectra1n/fjo/commit/f61ed62a12ba90559c6c465c33905f1f3b6f5075))
* **auth:** leave no renewed session in the keyring after a logout ([16b4dc3](https://github.com/perfectra1n/fjo/commit/16b4dc3dc239d3356ae86ebc364c8dc0d982a471))
* **auth:** log in at the https address of an instance that moved there ([15e6b4b](https://github.com/perfectra1n/fjo/commit/15e6b4b5f8ee9fd9c80caebaedcd3f9f225b5e58))
* **auth:** name the token an unread answer may have left behind ([ca8b155](https://github.com/perfectra1n/fjo/commit/ca8b155add432ce4cef26a33a473bfd4de3600b6))
* **auth:** never use the answer to a signature that did not count ([8cbdc6d](https://github.com/perfectra1n/fjo/commit/8cbdc6d1e50d622584ad0f9dd90dba1dd6f9910e))
* **auth:** put git's helpers back when setup-git fails halfway ([b1302e2](https://github.com/perfectra1n/fjo/commit/b1302e2d9964bade210cfcf9b9f401259b6e2339))
* **auth:** renew a session from before https at the instance's https address ([1454ffd](https://github.com/perfectra1n/fjo/commit/1454ffdca5e777d0d685db3d63d1a69b4e8e7cdf))
* **auth:** say all that a relayed signature allows, and which keys are unknown ([068c3f4](https://github.com/perfectra1n/fjo/commit/068c3f4090993650678d7c2564aaed809fcf9b26))
* **auth:** say what setup-git changes about redirects, and how to retry it ([f76c89d](https://github.com/perfectra1n/fjo/commit/f76c89dae4192607598e5e0c3a62130672abe0dd))
* **auth:** say when the saved web session cannot be read ([8a8acb3](https://github.com/perfectra1n/fjo/commit/8a8acb318879b98da4a8c954e88a15e1afb6a9c1))
* **auth:** send no configured header when a login asks whether there is https ([ea521a1](https://github.com/perfectra1n/fjo/commit/ea521a1933515f7c0b316f05c14e43f44150a5ea))
* **auth:** sign only what the user asked for ([3ea910e](https://github.com/perfectra1n/fjo/commit/3ea910e47b35a85df1b42d808e20c5b159a72162))
* **auth:** take back a renewed session after a logout though nothing could be saved ([780a2c6](https://github.com/perfectra1n/fjo/commit/780a2c6f4be3264d9bdc8b80acadcb72523e366a))
* **auth:** wipe an SSH key file from memory once it is read ([dc0a146](https://github.com/perfectra1n/fjo/commit/dc0a146155b941830e4ff5924e897a7af8e7cc9b))
* **avatar:** read no more of a file than an image can have ([e527f6e](https://github.com/perfectra1n/fjo/commit/e527f6ef7adfeaf82e18f7dcf847f91a56e8bbc9))
* **branch delete:** keep a branch when what its deletion closes cannot be read ([4864b10](https://github.com/perfectra1n/fjo/commit/4864b10adbedf02eaf7552bfb12d837902814c2a))
* **branch:** compare what Forgejo answered with what was asked ([dc98e29](https://github.com/perfectra1n/fjo/commit/dc98e296785293ba6934db2a0f56589182096d33))
* **branch:** delete no branch that open pull requests need unless told to close them ([ca0fd54](https://github.com/perfectra1n/fjo/commit/ca0fd549eef32e5eab9547a01cc2469adf32841c))
* **branch:** do not rename a protection rule into a glob ([6c2d986](https://github.com/perfectra1n/fjo/commit/6c2d986091316c78d4ffe6fb39d50c029bc09cc7))
* **branch:** name the pull requests a deletion closes ([10b1d66](https://github.com/perfectra1n/fjo/commit/10b1d6617f6e0a0b7b7ebc319c55feb6615f46d8))
* **branch:** refuse a rule that would replace the glob protecting the branch ([b1644a5](https://github.com/perfectra1n/fjo/commit/b1644a5328453b8c9699f759b78b0a8143b0a87b))
* **branch:** say when a protection rule never applies ([cc49ba3](https://github.com/perfectra1n/fjo/commit/cc49ba3f1681b729794bdb07c47dd01529aba4d2))
* **branch:** say when a rule there is never applies, and how to take a new one back ([351f2db](https://github.com/perfectra1n/fjo/commit/351f2db619ddf4000f10e6956e25cd2a5d7e6f7d))
* **branch:** show "every check" as all, and never narrow or drop it unsaid ([17772dc](https://github.com/perfectra1n/fjo/commit/17772dc3a7ec26924531cacfffdc992601099543))
* **branch:** take the exact name in unprotect ([b89cedb](https://github.com/perfectra1n/fjo/commit/b89cedb62f063d7da6dd38e2e2afc4cfcdb1f544))
* **ci watch:** fail at once when the server does not answer the first poll ([d756615](https://github.com/perfectra1n/fjo/commit/d756615c3454c11459dcac7720f87de6bfdd6734))
* **cli:** name branch delete and tag delete where a deletion failed ([536d706](https://github.com/perfectra1n/fjo/commit/536d70664151cc9dff78e4b45931925fe6d3384d))
* **cli:** refuse heads/NAME for a write when a branch is really called that ([833b8d3](https://github.com/perfectra1n/fjo/commit/833b8d3fd11c751e08d64130994cc54f87831dba))
* **commit:** fail commit status when its statuses are answered with a 404 ([15d0c9f](https://github.com/perfectra1n/fjo/commit/15d0c9fa61dc017e6dfca29baf0f3239551430f2))
* **commit:** refuse a filter that filters nothing ([e78474a](https://github.com/perfectra1n/fjo/commit/e78474a7943a4ace9066e97b21265077dc8e8d99))
* **commit:** say which of a branch and a tag compare -w opens ([72f3173](https://github.com/perfectra1n/fjo/commit/72f31739f984c9001a6fd875e584c1ec315c0197))
* **commit:** say which of a branch and a tag of one name is meant ([3cde5f3](https://github.com/perfectra1n/fjo/commit/3cde5f317138969084de6f03d21b716de47ee78e))
* **commit:** take HEAD as the commit checked out here ([2bc82d9](https://github.com/perfectra1n/fjo/commit/2bc82d98bfe915ed769487915558071beee51705))
* **completion:** keep a variable typed inside quotes in PowerShell ([c366566](https://github.com/perfectra1n/fjo/commit/c3665669189757235d5ca1306947a01c147b1dc9))
* **completion:** pass over an empty line in PowerShell, which would lose every candidate ([cc79083](https://github.com/perfectra1n/fjo/commit/cc79083367cabc8a0609ae9ac7b11a8bb56fb280))
* **completion:** read the line without running it, in one time limit ([f009335](https://github.com/perfectra1n/fjo/commit/f009335ab2f44ce587e33277cc5c431b310b8e00))
* **config:** drop a replaced token's scopes with the token ([5df50d7](https://github.com/perfectra1n/fjo/commit/5df50d7bb1639ad73a1796923f23519e79998404))
* **config:** keep a host setting that cannot be read until it is fixed ([5961904](https://github.com/perfectra1n/fjo/commit/59619042f84a9862797b686a377c40e80fa31c39))
* **config:** keep every key hosts.toml has, and say what an older fjo drops ([c8f36fc](https://github.com/perfectra1n/fjo/commit/c8f36fcb808e19f94c5f7011a8e221600d7b50fc))
* **config:** keep what other fjo processes save at the same time ([24cb067](https://github.com/perfectra1n/fjo/commit/24cb06700606a26b499981753e9fb7dbf24da28d))
* **config:** let config unset remove a setting too broken to load ([9a805ec](https://github.com/perfectra1n/fjo/commit/9a805ec5a63d3d30d8981b02c8b6d116aadb52e5))
* **config:** name the file that cannot be read, and run commands without aliases ([8226ab0](https://github.com/perfectra1n/fjo/commit/8226ab0aa40aceaf9ebd4884b213569139a7b9ab))
* **config:** never pick between two hosts that share an SSH name ([1a98488](https://github.com/perfectra1n/fjo/commit/1a98488673fa8088211637738e5db25d7cb0cca2))
* **config:** refuse a save of somebody else's file only when it changes it ([39ef84f](https://github.com/perfectra1n/fjo/commit/39ef84f5e668d6e15ccf2e1938c1f6b275e09c16))
* **config:** refuse the headers that are the connection's or a credential's ([357d140](https://github.com/perfectra1n/fjo/commit/357d1405086373153490491e878764d5b3997256))
* **config:** report the value in effect and what decides it ([96aa094](https://github.com/perfectra1n/fjo/commit/96aa09451a8e73e7a040ded2ad3fd879aede4626))
* **config:** save through a link, and say when the file is not fjo's to change ([b57c31b](https://github.com/perfectra1n/fjo/commit/b57c31bd5f9e80e6ac1fc0ae9f780f622839adff))
* **context:** decide by the operation whether a path names a repository ([4b56124](https://github.com/perfectra1n/fjo/commit/4b56124cceeba46d5b9075fa256e03b7e64f5a72))
* **context:** never guess between two hosts on one hostname ([ad64083](https://github.com/perfectra1n/fjo/commit/ad6408382706765e73669d123c4d2b9f7e5673e9))
* **context:** never look a named repository up on a guessed host ([989d3f0](https://github.com/perfectra1n/fjo/commit/989d3f054d4f596349e9c49c6685b76efd50faf8))
* **context:** stop when two remotes leave the instance of a repository open ([b891f22](https://github.com/perfectra1n/fjo/commit/b891f224ac45bd23e938d5050e0a2cc49a4d8caf))
* **core:** never panic on a Retry-After too large to wait ([6ec23ef](https://github.com/perfectra1n/fjo/commit/6ec23ef115a08526629343fea65f51c70ca20540))
* **core:** say to check a write whose answer was cut short before retrying it ([c8997b2](https://github.com/perfectra1n/fjo/commit/c8997b29f190e15ada667f51fc9bcb63ae926962))
* **core:** take only Forgejo's own 404 as proof that a repeated DELETE was done ([79e9019](https://github.com/perfectra1n/fjo/commit/79e9019009830dc249646206e46f5b4bbdc7cbd8))
* **cwd:** act on the repository --cwd names, whatever the environment says ([757631d](https://github.com/perfectra1n/fjo/commit/757631d6635ffe213fc28435a4c84a1e86ca3b11))
* **diff:** write a diff for a terminal as it arrives ([acc0323](https://github.com/perfectra1n/fjo/commit/acc0323cac31fa518388ede50e2c3760d1e58a11))
* **doctor:** act as the named login, and give only fixes that fix ([8cb128a](https://github.com/perfectra1n/fjo/commit/8cb128a6c2541b4d2eb88f8707b6fbd1dddb7b46))
* **doctor:** give no fix that may lose a login, a script or run in no shell ([9512945](https://github.com/perfectra1n/fjo/commit/95129452f17859fae670494b25a85e8c4bc49468))
* **error:** do not take an insufficient permission for a token without a scope ([de69811](https://github.com/perfectra1n/fjo/commit/de698110cf67bbec55ff0dbe464d8e52d78dcff2))
* **error:** give the answer "no" a command to read on with ([56e9c24](https://github.com/perfectra1n/fjo/commit/56e9c24e512be46907ec1a1a80d7ce3cce0aa2e6))
* **errors:** name the list of runners, secrets, variables and workflows ([8cd9987](https://github.com/perfectra1n/fjo/commit/8cd9987922509beebaa26fb6a3e6990529b513b7))
* exit 1, not 2, when Forgejo answers with success and leaves a change out ([a4ca58e](https://github.com/perfectra1n/fjo/commit/a4ca58e3dc132b3462a4864cc3dca9609979c256))
* finish a target that was partly done instead of naming it again ([6227651](https://github.com/perfectra1n/fjo/commit/62276519e1547ca5812a53a8a653caee89a3c3e6))
* finish a target that was partly done instead of naming it again ([53903f0](https://github.com/perfectra1n/fjo/commit/53903f03fc3fb5949518536b76da28b242b2c96e))
* **git:** fast-forward without a stash or a squash the user's merges are set to ([21ebf35](https://github.com/perfectra1n/fjo/commit/21ebf351b4e122a9619d10215f3a95bdc39e6acd))
* **git:** go by a remote's push URL for a push, and by its fetch URL for a fetch ([5d1f364](https://github.com/perfectra1n/fjo/commit/5d1f3642ae2dc4fa58f1ed24f061a086370e5925))
* **git:** go on after a checkout that only a failing post-checkout hook reports as failed ([a88c4d1](https://github.com/perfectra1n/fjo/commit/a88c4d1eb02669ad616f2d561a76aa797fa9e1da))
* **git:** know every URL that a remote pushes to ([fc5e6e6](https://github.com/perfectra1n/fjo/commit/fc5e6e6e0a5aedd6f6e8c943a5d9fbbcb4ed8ab5))
* **git:** never take the name of a branch for one of git's options ([377682d](https://github.com/perfectra1n/fjo/commit/377682d231817339db68714b16d3885f8d1bb0c9))
* **git:** read git's output the same whatever the user has it print ([7832c89](https://github.com/perfectra1n/fjo/commit/7832c89cd60fec5dbfd49c38ae0c4c6e9ac38e6f))
* **git:** refuse a checkout while a merge, rebase, pick, revert or bisect is going on ([4e9897d](https://github.com/perfectra1n/fjo/commit/4e9897d9b5ec3e1da9d6cae0a5b4457bda161784))
* have git, and the login to make, be about the account that was chosen ([d35b80d](https://github.com/perfectra1n/fjo/commit/d35b80d1c438854256e665e04fb18b841c9b22c3))
* **help:** show the long help of every command ([83739d0](https://github.com/perfectra1n/fjo/commit/83739d0f2827e58fa281201061ac5694945792cd))
* **help:** show the long help of the pull request commands ([f2c2a27](https://github.com/perfectra1n/fjo/commit/f2c2a27c14ef4f08ec2c0e4304d4df5f583cd0b3))
* **help:** show the long help of the review commands ([969a8ec](https://github.com/perfectra1n/fjo/commit/969a8ecf3b00a255b60297f8e3b6e39ba1d3201b))
* **http:** another instance's origin is no upgrade to https ([e182a99](https://github.com/perfectra1n/fjo/commit/e182a99d08de53562e7e8ded41b6276590f6a357))
* **http:** keep a host's TLS settings from an https proxy ([efbddaa](https://github.com/perfectra1n/fjo/commit/efbddaade72062f867fdcaed0d7b557a6108cebc))
* **http:** keep what a 404 says is missing beside a general message ([f133056](https://github.com/perfectra1n/fjo/commit/f133056e3b6f254f7a5aed34f57fb311ef8bfccb))
* **http:** let only a download leave the instance over a redirect ([68408c3](https://github.com/perfectra1n/fjo/commit/68408c39847a18aa536b9cba31873afbe6e35dfe))
* **http:** mask the secrets of an answer quoted in an error ([7789764](https://github.com/perfectra1n/fjo/commit/77897648cb2af2d05f22ee799c121c278fe5db9a))
* **http:** name the web path of a download cut off partway ([4b4b8f2](https://github.com/perfectra1n/fjo/commit/4b4b8f27198a1b1581db311ed77a7eafce4c0f85))
* **http:** never quote an answer that holds a credential ([f7ee1ad](https://github.com/perfectra1n/fjo/commit/f7ee1ada6e6cfa1e16c2f1eb39b52a21682cbac2))
* **http:** parse a request's address once, for every check and for sending it ([23568a2](https://github.com/perfectra1n/fjo/commit/23568a2195b5d33d4035ac271cfe8809b3b61fb7))
* **http:** read the router's own 404 as a missing endpoint ([96fc934](https://github.com/perfectra1n/fjo/commit/96fc9344b7a4347eddcb3a89a99a514a522bd9a4))
* **http:** refuse another Host header on a signed request ([24e7a8c](https://github.com/perfectra1n/fjo/commit/24e7a8cddfc18f7d775963958d2af11ee068e10d))
* **http:** report an answer cut off partway as a network failure ([52bfdfc](https://github.com/perfectra1n/fjo/commit/52bfdfcd617a46fbde712a295f95601cba588690))
* **http:** report an answer cut short as a network failure ([40f32b7](https://github.com/perfectra1n/fjo/commit/40f32b736fcac298cead0af138bbbefd3a07ec0f))
* **http:** report an answer cut short as a network failure ([44e231a](https://github.com/perfectra1n/fjo/commit/44e231a534f496aee9972b11e23daa6825f0c223))
* **http:** send a milestone's deletion again only after a rate limit ([7255164](https://github.com/perfectra1n/fjo/commit/7255164f58c8b3c87f56902150ec6922330e34a3))
* **http:** take only the instance's own move to https for one ([68e184c](https://github.com/perfectra1n/fjo/commit/68e184c625336114312bfa041646e315293ddfda))
* **http:** tell a connection that never opened from a request that was sent ([6f3e64b](https://github.com/perfectra1n/fjo/commit/6f3e64bbc4b0099a29e1d45bbfa8c89dd9997f82))
* **http:** time http_timeout from the last thing that moved ([f665493](https://github.com/perfectra1n/fjo/commit/f66549318d7c7892daf5fbc8aef7d25ba140a773))
* **issue,pr,milestone:** delete and rename by the exact name ([2dcc557](https://github.com/perfectra1n/fjo/commit/2dcc5578748900b6e561deca7842741601f853d3))
* **issue,pr,milestone:** keep a due date to the end of its day on the server ([00c7f6a](https://github.com/perfectra1n/fjo/commit/00c7f6af30ddc65f21c899149ffde1c57507d4e4))
* **issue,pr,release:** say that a listed file is gone, not that the server lacks a page ([5393dcb](https://github.com/perfectra1n/fjo/commit/5393dcbabb3aae2aaedad949c6c291367653163c))
* **issue,pr,release:** say that a signing login asked for a listed file as nobody ([759dbbe](https://github.com/perfectra1n/fjo/commit/759dbbef9f5fb96b8cb5ec4ae0e9e4ec1d8d5831))
* **issue,pr:** give every file of an issue and a comment in --json ([5a90186](https://github.com/perfectra1n/fjo/commit/5a90186b98ac2c587713d480f4c87bca45afe44e))
* **issue,pr:** print what was made when a later step of the command fails ([e8cfdff](https://github.com/perfectra1n/fjo/commit/e8cfdff457cc7b7a5cfc28222c6720eccef385f1))
* **issue,pr:** put an issue on the board whose title was typed ([3011ae1](https://github.com/perfectra1n/fjo/commit/3011ae1ce51d244b27d18a997f9b27bd2782b667))
* **issue,pr:** refuse a file the instance does not take before anything is written ([a44161a](https://github.com/perfectra1n/fjo/commit/a44161a77d3c43a034a71a498c585f8c602284c9))
* **issue,pr:** refuse a file the instance does not take before anything is written ([c796536](https://github.com/perfectra1n/fjo/commit/c79653686c16472a51f2a790d6fca99ffa991d03))
* **issue,pr:** say that dependencies are switched off before anything is written ([965bc54](https://github.com/perfectra1n/fjo/commit/965bc54d6fdabc69d4fb3d46833f3036ec7402fc))
* **issue,pr:** say what an edit did not change, and carry on after a step fails ([f67450d](https://github.com/perfectra1n/fjo/commit/f67450d35721f84945a23821c4d1da386ab8a1f9))
* **issue,pr:** tell files of one name apart with fjo's own commands ([ab9a3e4](https://github.com/perfectra1n/fjo/commit/ab9a3e42061b0c119d73f95ad9c5cdc8b43ab66c))
* **issue,repo:** answers that look like form markers, and what a repository setting drops ([5b7cb9e](https://github.com/perfectra1n/fjo/commit/5b7cb9e92dbcf70a92a3f66217c3660e19a9d105))
* **issue:** confirm a label's removal though the edit was not answered ([c08e5dc](https://github.com/perfectra1n/fjo/commit/c08e5dcad24abb947502b89742ccd7b34a58df49))
* **issue:** list every step of an edit that failed ([acb8521](https://github.com/perfectra1n/fjo/commit/acb852157269dbd2efcc48ed3dc7528d2b1afe49))
* **issue:** name the board that was taken to a script too ([76e55c7](https://github.com/perfectra1n/fjo/commit/76e55c7eb700f2f3e15c884db202d42f24b9c9d0))
* **issue:** name the milestone somebody else chose ([3e044cc](https://github.com/perfectra1n/fjo/commit/3e044cce89c79d829f6d57cc5f6d9dd1b0e9ed0e))
* **issue:** refuse a --ref that names no branch or tag ([72708ff](https://github.com/perfectra1n/fjo/commit/72708ffed8fce340f1ca0742db4d6fae5766b252))
* **issue:** refuse a due date that no timestamp can hold ([3844ffa](https://github.com/perfectra1n/fjo/commit/3844ffac8212a9876c8ee7c30b1b4fc485365722))
* **issue:** refuse two labels that exclude each other ([30efc5a](https://github.com/perfectra1n/fjo/commit/30efc5a607334de94d654fea1744cd472404d1f7))
* **issue:** set due dates and dependencies without reading the repository ([39f1dec](https://github.com/perfectra1n/fjo/commit/39f1dec7ee8052b6622ff5f8f9522f3d07d5fc53))
* keep that a write may have arrived in an error written as JSON ([3626577](https://github.com/perfectra1n/fjo/commit/3626577e35183c7d0116c6c0cf9d11c1c381c63b))
* keep the finishing commands of a target when a later one stops the batch ([b8097dd](https://github.com/perfectra1n/fjo/commit/b8097dd61142cf0caf8e28c273ef3331f7867677))
* keep the finishing commands of a target when a later one stops the batch ([5d2d46f](https://github.com/perfectra1n/fjo/commit/5d2d46f1c33177b4a3fd2be7b8017d8874a7491c))
* **label:** keep names that differ only in case apart ([604baeb](https://github.com/perfectra1n/fjo/commit/604baebbac1424c8ce73121debc825af46479b89))
* **label:** read flags from the third field of a label file only ([2025fdc](https://github.com/perfectra1n/fjo/commit/2025fdcb51d7a3a71e625eb9d902c2a0780f959a))
* let commands about no repository run beside an instance saved twice ([f070170](https://github.com/perfectra1n/fjo/commit/f070170bbd5033302e8daff91abddb96d8679332))
* **milestone:** list the issues of a milestone whose id is the title of another ([865a0cb](https://github.com/perfectra1n/fjo/commit/865a0cbdd0a49bbb10282741a33f4765b4e4fbb9))
* **milestone:** send the deletion of a milestone once ([940a9d5](https://github.com/perfectra1n/fjo/commit/940a9d5ffa6ee37a6df4fd1cb444a95931fd190c))
* **mirror add:** say what a refusal without a reason is likely about ([61d755e](https://github.com/perfectra1n/fjo/commit/61d755e22404dc517a982e05fcd25712efaec284))
* **mirror add:** send Forgejo's default interval when none is given ([33b2ef8](https://github.com/perfectra1n/fjo/commit/33b2ef8f3ebb48fbe4b4b683e4b0894335bee7e4))
* **mirror add:** warn of a stored credential and of missing LFS without a terminal ([b3c4026](https://github.com/perfectra1n/fjo/commit/b3c4026a1815d77aa6cbc6a7740c6b51dd328f4a))
* name the command that shows what Forgejo left out ([e597209](https://github.com/perfectra1n/fjo/commit/e59720996ce2f29c694a63d4047f3748da13f09b))
* **nodeinfo:** say that federation is off, not that this is no Forgejo ([f638a95](https://github.com/perfectra1n/fjo/commit/f638a95ffc451e4820980b9c1ab47b4e5a8522e7))
* **notification:** give up on a server that always asks for more time ([9786d08](https://github.com/perfectra1n/fjo/commit/9786d08b231e22dafbfc9a9fd2513d1f099e7e8d))
* **notification:** keep a watch going through a proxy's 404 or page ([177155d](https://github.com/perfectra1n/fjo/commit/177155d5459e49a79d7250b5c66bb00d22e93d41))
* **notification:** say why a watch never got an answer ([1909e75](https://github.com/perfectra1n/fjo/commit/1909e75c45485cbf49f55a60a92f69d695b3e519))
* **notification:** tell arrivals from what the first check left out ([4bd566c](https://github.com/perfectra1n/fjo/commit/4bd566c6121e61941850c447ab4a1c3364e58330))
* **notification:** wait as long as the server asks between checks ([8a3a03b](https://github.com/perfectra1n/fjo/commit/8a3a03b6591e66aa2c41d181d077d6e294878a6c))
* **notification:** write the header of a --csv watch that saw nothing ([28495ba](https://github.com/perfectra1n/fjo/commit/28495ba59eec536a34438129ada7e0145fca47c0))
* **org:** judge the removal of a member by Forgejo's answer to it ([0eba0b0](https://github.com/perfectra1n/fjo/commit/0eba0b084f072acdc05564ae05b1fb102837de51))
* **org:** name the exact command for each remote left behind by a rename ([14a4683](https://github.com/perfectra1n/fjo/commit/14a4683aa5e7284364480be351cdd485478c1a37))
* **output:** show marks that change the direction of text ([264a191](https://github.com/perfectra1n/fjo/commit/264a1918f5b5780a9eef8ddd095153a46f1d010b))
* **package:** name what delete --all deleted when it fails partway ([1796ab4](https://github.com/perfectra1n/fjo/commit/1796ab4fadb72b5be52c0bd73a870ea4626ca03d))
* **package:** offer the rest after a file too large, and nothing after a redirect ([28b7d00](https://github.com/perfectra1n/fjo/commit/28b7d00f358362cb02140ea79d4e908ca564b606))
* **package:** print no address for an upload that was only previewed ([1cb17c4](https://github.com/perfectra1n/fjo/commit/1cb17c450f6e201988a4a4b8ea843d484772ecea))
* **package:** read only Forgejo's own 400 as a package without a link ([4238bbc](https://github.com/perfectra1n/fjo/commit/4238bbc81856e5d4411b6501986aee6abec73259))
* **package:** refuse a name that is two packages differing only in case ([06f96af](https://github.com/perfectra1n/fjo/commit/06f96af5ee6c67c1168dd9dbd1abca4f6027d9d9))
* **package:** refuse to change a package found only in another case ([77d7211](https://github.com/perfectra1n/fjo/commit/77d7211a4736c5b115c672ad0e27c90a264ef12a))
* **package:** say when an upload is over the registry's quota ([5bc125e](https://github.com/perfectra1n/fjo/commit/5bc125e73a8ddfd3646cdbf02bc345f49e0d44f7))
* **package:** take a version as gone only when a new listing leaves it out ([daf30f5](https://github.com/perfectra1n/fjo/commit/daf30f5c4be31d251e2467dfab3981aed54f2031))
* **package:** take only 201 as an upload the registry stored ([cee515c](https://github.com/perfectra1n/fjo/commit/cee515cfaf0ea614861b138e1dd9fa719537ca84))
* **pin:** move a pin no further than the last position there is ([884e2d4](https://github.com/perfectra1n/fjo/commit/884e2d44e639dae3a39a21a1460e5adf1a58bf57))
* **pr backport:** do not push a backport that lacks a commit without asking ([d8839af](https://github.com/perfectra1n/fjo/commit/d8839af574c8119f856307e0598570d2bec22c74))
* **pr backport:** keep a worktree with a hidden file whose name git quotes ([8d267fe](https://github.com/perfectra1n/fjo/commit/8d267fec3352748b3cec051c25b4e8c0c463c935))
* **pr backport:** keep the lines of a message that begin with a number sign ([4bd0515](https://github.com/perfectra1n/fjo/commit/4bd051569d77e562cecb0ece58e66ec6a32979b8))
* **pr backport:** remove a worktree only when nothing in it can be lost ([f07a4da](https://github.com/perfectra1n/fjo/commit/f07a4dadbdbf286ef17a3f24f6fe360172967e58))
* **pr clean:** exit 1 for what changed on the server meanwhile ([8926968](https://github.com/perfectra1n/fjo/commit/8926968ec03cacb452bb35d45acf27c5118d617d))
* **pr create:** say before an AGit push what it leaves out ([f7c4cb0](https://github.com/perfectra1n/fjo/commit/f7c4cb0c3387981c3d8a7a4e4598f4dda73e1c90))
* **pr merge:** delete a fork's branch that is left after the merge ([4f321fd](https://github.com/perfectra1n/fjo/commit/4f321fd86fe7f8133ba08cfc6985d22588f0ce35))
* **pr merge:** look everywhere a plain deletion of a branch closes pull requests ([8c7a399](https://github.com/perfectra1n/fjo/commit/8c7a3993a0fa2cdd8fe145bbc92a1a9f5697039d))
* **pr review:** ask before a pending comment that mentions an issue ([adf63ea](https://github.com/perfectra1n/fjo/commit/adf63ea5d533a80ecaac26074c179907354149df))
* **pr review:** find an address that a table glues to another one ([06230a5](https://github.com/perfectra1n/fjo/commit/06230a56469ab488b1e985701a5ca115183bc17c))
* **pr review:** save a piped or typed text that was not sent ([78a6ede](https://github.com/perfectra1n/fjo/commit/78a6ede11d51b11af7a5f694ff15e473e1ee1309))
* **pr:** advise what closes no stacked pull request when a merged branch is left ([f20e1a9](https://github.com/perfectra1n/fjo/commit/f20e1a9691d1251773c84d3da2686d25da665d10))
* **pr:** check out a head like `feat/x` under its own name where git has room for it ([a9ba2ac](https://github.com/perfectra1n/fjo/commit/a9ba2ac5365e529f178a8ca53f84b0882c0d745f))
* **pr:** clean no branch of a pull request that was opened again ([0211945](https://github.com/perfectra1n/fjo/commit/0211945fc9ca659e9043542aceada77976317207))
* **pr:** count a required check that has not reported as pending ([0dadb54](https://github.com/perfectra1n/fjo/commit/0dadb5422bdc28f688dd25b2418336c8d4d262ff))
* **pr:** delete a head branch though some forks cannot be asked ([4b57a04](https://github.com/perfectra1n/fjo/commit/4b57a0491502066d3dc1157fe2482c1e0cffa572))
* **pr:** explain a failed --auto like a merge, and read a manual merge back ([1ff1545](https://github.com/perfectra1n/fjo/commit/1ff1545522fab53bdfd407d646f68cbea3b530c6))
* **pr:** fail with exit 1 for what Forgejo leaves out, and print what was made ([30ba72d](https://github.com/perfectra1n/fjo/commit/30ba72d6586bd6417a98a2724682bd638469777f))
* **pr:** file the comments of a review on the head they were checked against ([abbdbb9](https://github.com/perfectra1n/fjo/commit/abbdbb922532af6dfa7a81363b20649ad3bc8de3))
* **pr:** find an old line in the file that has one when two share its name ([c489aed](https://github.com/perfectra1n/fjo/commit/c489aeda78fdbe72840ef246e48836c965362978))
* **pr:** give the lines of a review comment as the diff has them, and answer it on all of them ([089ff79](https://github.com/perfectra1n/fjo/commit/089ff79448c0f257e1d214b7d67e1435f069d4fa))
* **pr:** go by the list of reviews for who is asked, and refuse the author as reviewer ([28e2dd7](https://github.com/perfectra1n/fjo/commit/28e2dd7d0b1e4864ef0cd3419f63ffcbcd5ac40c))
* **pr:** keep a backport's worktree when it has files that git ignores ([09cd2fc](https://github.com/perfectra1n/fjo/commit/09cd2fc068da53a5bf9eff42f4c52e806e7541f4))
* **pr:** keep a head branch that a pull request in a fork comes from ([703db1c](https://github.com/perfectra1n/fjo/commit/703db1c7cecb2032b3bff0d500765619bf9be628))
* **pr:** let `merge -d` pass over pull requests that a fork does not show ([4872fe4](https://github.com/perfectra1n/fjo/commit/4872fe48dda75664552e3bc3d9e69510da9442db))
* **pr:** let `pr backport --continue` finish the cherry-pick itself ([ebb899e](https://github.com/perfectra1n/fjo/commit/ebb899e6fd14728ce011a7bd8a6c7d1f219907a3))
* **pr:** let a wait for checks end when the head it is for moves ([b0cc34a](https://github.com/perfectra1n/fjo/commit/b0cc34a2e9bf7bcbc2b1f1e51c42c0347648b5be))
* **pr:** look again at what a review depends on right before it is sent ([297f3ad](https://github.com/perfectra1n/fjo/commit/297f3ad0598cd8910a5a3ee84dfc5f2a7e61326f))
* **pr:** make a backport in its own worktree also when git names another repository ([794290a](https://github.com/perfectra1n/fjo/commit/794290ae3f5b2340808b917e57fbf01d9fd324ec))
* **pr:** name the branch that is in the way of the one to check out, and the flag for another ([7fcee64](https://github.com/perfectra1n/fjo/commit/7fcee64faf432e869c91d41247094ea2e90c89c5))
* **pr:** name the commits a checkout leaves behind on a detached HEAD ([c8f79d1](https://github.com/perfectra1n/fjo/commit/c8f79d191495a6fc5e83244ff8c50d47f45f2980))
* **pr:** name the merge commits whose own changes a backport leaves out ([8203661](https://github.com/perfectra1n/fjo/commit/8203661962b4dbdf1b93dee7ad4e1af59b87800f))
* **project:** close an owner's board an unanswered edit may have opened ([c151c7c](https://github.com/perfectra1n/fjo/commit/c151c7c4ea7e77075482c5a37db130d18b6a6b9d))
* **project:** refuse a page that is not the one asked for ([4c6acdb](https://github.com/perfectra1n/fjo/commit/4c6acdb73a3b3fa7284e4f8dcf551148fe63cb70))
* **project:** tell an edit that arrived by what the board holds ([45b2b4d](https://github.com/perfectra1n/fjo/commit/45b2b4de91c321b8f6b753db5f3a4bc68adbfcaf))
* **protection:** warn that an allow-list edit may drop hidden names ([9dccd9f](https://github.com/perfectra1n/fjo/commit/9dccd9fa5b32d101835eb69497fbb951d10942d9))
* **pr:** print a pull request that was opened when a later step fails ([4fc6e28](https://github.com/perfectra1n/fjo/commit/4fc6e281ae026f1f2a4c1a88bdd29290213a8237))
* **pr:** refuse a backport up front where no remote pushes to the repository ([4647e9d](https://github.com/perfectra1n/fjo/commit/4647e9d6b4ce82fcd716d94e94fab883e7328a6b))
* **pr:** review only what was looked at, and keep a pending review to its author ([8c37c83](https://github.com/perfectra1n/fjo/commit/8c37c835d20b5de3ff09809d466c98176a2e3e3b))
* **pr:** say once that a merge may be scheduled all the same ([0e7e045](https://github.com/perfectra1n/fjo/commit/0e7e045ecdbdae1ea02825c2bf5ca3de607add7b))
* **pr:** say whose review is to be deleted, and what it is ([e90a490](https://github.com/perfectra1n/fjo/commit/e90a490d96fed6c8b3e28cc4aff18f33fef6e41f))
* **pr:** show what a backport would do, and say that a clone is needed ([4c78c1a](https://github.com/perfectra1n/fjo/commit/4c78c1ac15fdd38fdb09a4d35b33f88e6e2b69ca))
* **pr:** stop a backport at a conflict that rerere has resolved from memory ([19ec2ea](https://github.com/perfectra1n/fjo/commit/19ec2ea967c503aae35192088a53174a7402f228))
* **pr:** submit a pending review from its own text in the editor ([d33fa32](https://github.com/perfectra1n/fjo/commit/d33fa3206645fc798ed4a2fb2c9ec16913f32f69))
* **pr:** take only Forgejo's own 404 as a commit without checks ([536a4d1](https://github.com/perfectra1n/fjo/commit/536a4d192e96db7e604384835599e28631b6b49c))
* **quota:** judge usage as Forgejo does ([ab0382a](https://github.com/perfectra1n/fjo/commit/ab0382a942ffe837fa2fcb39a124c463be57eef9))
* **quota:** know the wiki subject by the name Forgejo has ([eb5d467](https://github.com/perfectra1n/fjo/commit/eb5d467171b79069c26e9268d639963c3e336858))
* **quota:** say that a group refuses what none of its rules covers ([2de00a0](https://github.com/perfectra1n/fjo/commit/2de00a01e4f3e67955ebe23c4a11d35295ccf332))
* **release,admin:** print what was made when a later step fails ([cb8dbaa](https://github.com/perfectra1n/fjo/commit/cb8dbaa5f4e08f69b3e3671fe84bd13f43bb57df))
* **release:** act on the exact tag, not one that differs in case ([95d2ca3](https://github.com/perfectra1n/fjo/commit/95d2ca3cf69f009715df8ad9a54b15b4c99db974))
* **release:** count drafts among the tags --cleanup-tag could mistake ([defa5c7](https://github.com/perfectra1n/fjo/commit/defa5c7210935ec3d9920a0c2249d03a97c01075))
* **release:** delete and rename an asset by its exact name ([2efcc7c](https://github.com/perfectra1n/fjo/commit/2efcc7cae77c5acb7d2f108ab6d9ed5eeda96f25))
* **release:** find a release behind a tag that differs only in case ([b9999d8](https://github.com/perfectra1n/fjo/commit/b9999d898d43a55d7e0ce72e1875a9c5b664d89a))
* **release:** replace what an interrupted upload --clobber left behind ([db0c9bf](https://github.com/perfectra1n/fjo/commit/db0c9bf58022f9e65c3162dbb68969427e8c9e30))
* **release:** say that --target moves no tag only when there is one ([a143f19](https://github.com/perfectra1n/fjo/commit/a143f19d96923f463e0cda2465113cc32e601e7c))
* **release:** show the escapes in the tag of the latest release ([9f93401](https://github.com/perfectra1n/fjo/commit/9f93401242d0c57ef702be3b15016bf7d297ae0a))
* **repo create:** print the new repository when a step after it fails ([204f528](https://github.com/perfectra1n/fjo/commit/204f528b34ce9664cc763f78f025ccd14e511c93))
* **repo create:** take a team that already has access for one that was given it ([d01be02](https://github.com/perfectra1n/fjo/commit/d01be02c729a355c8c6d6d0788c3dda4b4008272))
* **repo edit:** exit 1 for a setting Forgejo passed over ([d12493b](https://github.com/perfectra1n/fjo/commit/d12493b55e3bf64f451bf03ff725ce5ca222aefa))
* **repo edit:** keep passwords out of --debug, and ask by the default branch the edit leaves ([512abbf](https://github.com/perfectra1n/fjo/commit/512abbf5202629a5d51009a6742a53f2832c1e4c))
* **repo edit:** never send a visibility for a fork, and say what a change does to the forks ([2d40ccb](https://github.com/perfectra1n/fjo/commit/2d40ccbdfe6912a2a672608e4815f4e97df30737))
* **repo fork:** print the fork when a step after it fails ([31aaa7d](https://github.com/perfectra1n/fjo/commit/31aaa7d234bfbb426b989f406f12cd9d5bc0d346))
* **repo list:** name descriptions in what an organization's page searches ([0f4103e](https://github.com/perfectra1n/fjo/commit/0f4103e2856b31b9496348b537468b96fb407037))
* **repo list:** refuse --starred and --watched for an organization in the terminal too ([22288ad](https://github.com/perfectra1n/fjo/commit/22288ad466f64eaf61b0964a2ecf29ebd277742d))
* **repo list:** say what --topic comes to on an organization's page ([f257641](https://github.com/perfectra1n/fjo/commit/f257641bf6d5bf893a83eea606f806afa7ad911b))
* **repo migrate:** offer to delete only an empty repository, and say an import may still run ([baa40af](https://github.com/perfectra1n/fjo/commit/baa40afe861fab69bc0a316c31835a9713ef8d38))
* **repo migrate:** offer to delete only what holds nothing at all, under its own name ([5f2a8e4](https://github.com/perfectra1n/fjo/commit/5f2a8e41554497c0166523c19f30cbdf5e7ce79b))
* **repo migrate:** refuse a source credential the importer would not use ([475344d](https://github.com/perfectra1n/fjo/commit/475344d84d66beed607d1d709b199933317bcac5))
* **repo migrate:** refuse what the source forge's importer cannot copy ([3a613c7](https://github.com/perfectra1n/fjo/commit/3a613c7b23ad170c6fae09219e70a70352a1acf9))
* **repo sync:** have a merge in progress finished before anything else ([c8f7f4c](https://github.com/perfectra1n/fjo/commit/c8f7f4cf6e9395d4cdeed3294876cb8f26e390b5))
* **repo:** give upstream the SSH address the server names on a fork --remote ([bd4f42e](https://github.com/perfectra1n/fjo/commit/bd4f42e5a60c42bb51b7834407b0b1b4af756b68))
* report the failed step of a command whose output cannot be printed ([df8100a](https://github.com/perfectra1n/fjo/commit/df8100acfae8a821deb7e5bc80423ff471a68103))
* **repo:** sync a branch that is not checked out by the rules of one that is ([0c09377](https://github.com/perfectra1n/fjo/commit/0c09377d7b70a64289deb59e96f0c1ee0ac7ccb2))
* **repo:** take a fork that is only ahead of its base for up to date, not for diverged ([9f25eae](https://github.com/perfectra1n/fjo/commit/9f25eaebd29bc09fbac5a09d16207a05c5dfd560))
* **run download:** do not follow a link named like an artifact ([d4a6806](https://github.com/perfectra1n/fjo/commit/d4a68069b17084d8c496f080320c166792b9cf44))
* **run download:** refuse two entries of one name, and keep a colon in one ([a08dd0a](https://github.com/perfectra1n/fjo/commit/a08dd0ac508a434b55d9d1b7adde1c65f78f368a))
* **run download:** say which logs --logs has, and how to pick a name by its case ([526296d](https://github.com/perfectra1n/fjo/commit/526296d14da9062bb4fe4de604a3e0053c22f961))
* **run logs:** fail a follow that printed no log at all ([bcbb4f5](https://github.com/perfectra1n/fjo/commit/bcbb4f5302a3d2dc4feae01c607eddee217a45e6))
* **run:** follow a job from its run's list where it has no route of its own ([bc8455c](https://github.com/perfectra1n/fjo/commit/bc8455c3b50b813a009f45db11b2623ecbb263f7))
* **runner:** read digits as an id, and act on no name from a moving list ([e97fabd](https://github.com/perfectra1n/fjo/commit/e97fabd0cad200bcb56f303920b44421786686e5))
* **run:** ride out a restart from the first poll to the last read ([e8237ef](https://github.com/perfectra1n/fjo/commit/e8237ef2832a01848c7d1ac84fd8692c32979840))
* **run:** say how a cancelled run reads afterwards ([d2bf5ca](https://github.com/perfectra1n/fjo/commit/d2bf5ca02ddb4788d8e3c2020dc664a6604b2367))
* **run:** say that a log is gone, not that its job was rerun ([3bd8c90](https://github.com/perfectra1n/fjo/commit/3bd8c90fe0e4b0a302ac7c6cf7587d57ed54d069))
* **run:** take a part of a log only when it is all of the rest ([cbd8a03](https://github.com/perfectra1n/fjo/commit/cbd8a032db6ddf9dccffa6c46e0d0fa8a8af10dc))
* **run:** unpack an archive that names a directory twice or its own root ([181cb7c](https://github.com/perfectra1n/fjo/commit/181cb7c7c3a82f4205da8f44600ebc701a454e65))
* say once that a write may have arrived all the same ([1546dd3](https://github.com/perfectra1n/fjo/commit/1546dd32386574f59a935b9a6636479a7f5ad300))
* say once that a write may have arrived where the command says it itself ([7935b42](https://github.com/perfectra1n/fjo/commit/7935b42bf036ad29671146386115b971688ed9da))
* **search:** decide from the results whether a label or milestone filter worked ([566e491](https://github.com/perfectra1n/fjo/commit/566e491a8871979703d1f739faa36461fa19462a))
* **search:** hold `search repos` to every kind and visibility asked for ([bde8a9b](https://github.com/perfectra1n/fjo/commit/bde8a9bd8d9a9279d7f6db231f9ba8ec8e9dfa75))
* **search:** leave the spaces around a label or milestone name out of it ([3ae138b](https://github.com/perfectra1n/fjo/commit/3ae138b3df2fb12a90816cc2522eaa64578099a8))
* **search:** refuse a filter that Forgejo would leave out ([d586b47](https://github.com/perfectra1n/fjo/commit/d586b47a131292746678d81a9d98370c63ed777e))
* **search:** refuse a label that a repository shares with its organization ([fb73faf](https://github.com/perfectra1n/fjo/commit/fb73fafc701ac522547f0e615be2618b5aeb9a44))
* **search:** tell a renamed, a hidden and an unreadable user apart ([20441a7](https://github.com/perfectra1n/fjo/commit/20441a778f264efcf2532b697b036465363dfac7))
* **secret:** say what became of each entry of a file that is not all set ([093292a](https://github.com/perfectra1n/fjo/commit/093292a96b56dfd04a99b519277a929079934f6a))
* **status:** drop a failing run that any later run has fixed ([d53f271](https://github.com/perfectra1n/fjo/commit/d53f271f1b2bc3d61e27c58b0b0eb1e2d31b0a6d))
* **status:** look past a skipped run to the failure before it ([7ced0db](https://github.com/perfectra1n/fjo/commit/7ced0db19f38f4377bdf4c3add241eacfc904ca8))
* **status:** say which sections --limit cut ([1e3608d](https://github.com/perfectra1n/fjo/commit/1e3608d776f283c9b6af690f5a3d3a6822f0d010))
* **status:** say why the failing runs are left out ([6353d17](https://github.com/perfectra1n/fjo/commit/6353d177de49c95fae749684afc12ce0707a1c08))
* **tag:** fail when Forgejo says it deleted a tag that is still there ([49874b2](https://github.com/perfectra1n/fjo/commit/49874b28445b6b1bbd5c3bb5cd0421ad68ee0d32))
* **tag:** read \p{...} in any case, and refuse groups nested too deeply for Go ([77d1b32](https://github.com/perfectra1n/fjo/commit/77d1b329cd5a1215a0917b972289f4c07facb6cc))
* **tag:** refuse a regular expression Forgejo cannot read ([6af7a33](https://github.com/perfectra1n/fjo/commit/6af7a33500b914a4ef5a08b640f74780322a9204))
* **tag:** refuse to delete a tag another differs from only in case ([167119d](https://github.com/perfectra1n/fjo/commit/167119db04f8027c6c68d57f82bc07f1aa532375))
* **tag:** take a pattern between slashes that starts with // for what it is ([f071b7b](https://github.com/perfectra1n/fjo/commit/f071b7b6661277e992eb88d16145e99981909274))
* take the exact name in every command that deletes or renames ([6a5f450](https://github.com/perfectra1n/fjo/commit/6a5f4502f37522138f5da2d21589b2f8b63721b6))
* **team:** keep --permission beside --unit to the units it is for ([2e57ade](https://github.com/perfectra1n/fjo/commit/2e57ade9551bc80baad1f93a008d5b0da6191eba))
* **team:** say that --no-all-repositories takes no repository away ([119a38a](https://github.com/perfectra1n/fjo/commit/119a38a5f40dcd48227f025afc93e7392dd5ac31))
* **team:** say when there is nothing to remove ([6602b38](https://github.com/perfectra1n/fjo/commit/6602b3847548ec798f3edaebe5c453a672d13f1c))
* **team:** send every removal, and never read a failed lookup as an answer ([5c8dc65](https://github.com/perfectra1n/fjo/commit/5c8dc658633503953f91e09108ad3c900a77bc5c))
* **user:** add an address to another account with --sudo, and say when a token is lost ([2fcbb0a](https://github.com/perfectra1n/fjo/commit/2fcbb0ae5389bfc3dc2adcb9cab58f905bac6909))
* **user:** answer not found for a token number that no token has ([5078d87](https://github.com/perfectra1n/fjo/commit/5078d874238be5f15f59a82924020cedc2acb04d))
* **user:** delete the token of that name when the name reads as a number ([9c8a1f3](https://github.com/perfectra1n/fjo/commit/9c8a1f328d516c41386c4e73057c86a370c252e5))
* **user:** fail gpg-key verify when the key is not verified after it ([b30816d](https://github.com/perfectra1n/fjo/commit/b30816d2ad2feb49ae77a3fe8d6714f6d89b9e06))
* **user:** show what an edit changed when Forgejo left a part of it out ([6a4722c](https://github.com/perfectra1n/fjo/commit/6a4722c14b902e9ae7dc70687e8ca161d7540fd1))
* **webhook:** refuse an edit that ends "all events" unless told to ([fa0fbed](https://github.com/perfectra1n/fjo/commit/fa0fbed243652358f30ced7c96c58ec562ed8474))
* **webhook:** say that a hook with every event only looks set to all ([9054437](https://github.com/perfectra1n/fjo/commit/90544378bf344aaa4e508d7d43b64140c28b523b))
* **web:** say that a write with no answer may have arrived ([7037f2d](https://github.com/perfectra1n/fjo/commit/7037f2dd540977220af95c444a65b688835e157a))
* **workflow:** refuse an input Forgejo would drop or misread ([df2bed0](https://github.com/perfectra1n/fjo/commit/df2bed07730b3bf5c1ca2be52e0f6b0927a4f8ee))
* **workflow:** refuse an input only for what Forgejo reads in the file ([ba91fc7](https://github.com/perfectra1n/fjo/commit/ba91fc719b979d8f624e13167aabf316031ac223))


### Performance Improvements

* **run logs:** follow a log by asking for what is new of it ([7206e1c](https://github.com/perfectra1n/fjo/commit/7206e1c49f6a17388572317ca83a8793a9544652))


### Code Refactoring

* **ci:** share how a checkout's branch or commit is found ([e0eebb4](https://github.com/perfectra1n/fjo/commit/e0eebb41590c3917ff438613a63d1872aebeb29c))
* **core:** read Go durations below the binary ([46682c1](https://github.com/perfectra1n/fjo/commit/46682c1b72b35a00a793cc50f0070c1d022366bf))
* **git:** drop git steps that no command takes any more ([fa81fec](https://github.com/perfectra1n/fjo/commit/fa81fec7077c4954dc1d0a1a339e4016ac811ced))
* **issue,pr:** split what an edit looks up and sends from how it is carried out ([c9af42f](https://github.com/perfectra1n/fjo/commit/c9af42fe1247465b5d8e6ec4ea040090d077be70))
* **issue:** fetch the matching issues apart from printing them ([bba3290](https://github.com/perfectra1n/fjo/commit/bba32902d3e1a6f9a1a963476757fb3065de1576))
* **issue:** send the patch of an edit in a function of its own ([e145e02](https://github.com/perfectra1n/fjo/commit/e145e02f5e80371b13d697b030f6b4043b15e3f4))
* **pr:** send the patch of an edit in a function of its own ([a7bcbe5](https://github.com/perfectra1n/fjo/commit/a7bcbe5882a0a2161e6b02f7332ce1271a0f6618))
* **pr:** split what pr edit does into its steps ([82de436](https://github.com/perfectra1n/fjo/commit/82de4363dbd5e0fe818cbaa674c8df268c9c83d1))
* **quota:** make admin quota the same commands as quota ([65dbdd9](https://github.com/perfectra1n/fjo/commit/65dbdd9b6ffc539e1a27ad1d8998ff5657d1fad6))
* **run:** split the command into one module per subcommand ([cdef5a2](https://github.com/perfectra1n/fjo/commit/cdef5a2fb8d79df79a664b803bd76c3bcbcf6c9c))
* say what was done when a command stops partway, and print commands that work ([8902974](https://github.com/perfectra1n/fjo/commit/8902974ea9d869c67c091233b2e10c1dbcc6c108))
* **support:** read a 404 in a wait with Error::not_found ([5b0a34e](https://github.com/perfectra1n/fjo/commit/5b0a34e3718ac4685b918583197018e0b1ea21b9))


### Documentation

* **completion:** drop a link to a function that is gone ([58df153](https://github.com/perfectra1n/fjo/commit/58df1535d5336af06e8f22396bed1963599daed4))
* **completion:** say what a TAB does not do, and which shells were tried ([15e2b80](https://github.com/perfectra1n/fjo/commit/15e2b80f018677355053ae4ddacfb2de0b6de14a))
* **config:** do not link a public page to a private item ([6c2d59c](https://github.com/perfectra1n/fjo/commit/6c2d59cd49cffed86f5d5c0ba3a74474c6dce8cd))
* **config:** say what http_timeout cannot promise ([a893d75](https://github.com/perfectra1n/fjo/commit/a893d754a90335702eec57e9f2966562229739f8))
* **config:** wrap the note on settings left out ([2021b56](https://github.com/perfectra1n/fjo/commit/2021b56aac1cd33f678ce94c991a7890ee8b62f7))
* **core:** do not link a private item from public docs ([b172a88](https://github.com/perfectra1n/fjo/commit/b172a889f600fee39f803c2cfd9a8afb684f62c4))
* **git:** name a private list without a link ([d651030](https://github.com/perfectra1n/fjo/commit/d65103049405822bd74a49d10be451ccc642b09d))
* **issue:** say how early a due date can end ([2a20ea8](https://github.com/perfectra1n/fjo/commit/2a20ea84459d46df3b2a859febb91467c1376ff5))
* name the issue commands that refuse the number of a pull request ([cd36ff7](https://github.com/perfectra1n/fjo/commit/cd36ff730e35c99c4135bd8cc54c4de35d920930))
* name the issue commands that refuse the number of a pull request ([5223fbc](https://github.com/perfectra1n/fjo/commit/5223fbc52f79f6df9d064dc86d0690cd7de5d406))
* **pr:** fix two links between items ([adaec61](https://github.com/perfectra1n/fjo/commit/adaec61f7a4c597c8caae3f5fddbc47d29dab284))
* **pr:** link the function `write`, not the macro ([414be17](https://github.com/perfectra1n/fjo/commit/414be170a426dc9f2b23d906baf0a3401806b1f2))
* **pr:** say which scope an edit of labels needs ([cab8679](https://github.com/perfectra1n/fjo/commit/cab8679886707663364d86c4fb5ca1528ce9bc67))
* **release:** say that --clobber deletes what an interrupted one left ([5211936](https://github.com/perfectra1n/fjo/commit/52119361788e6e217d420ca77764996ba691817f))
* say how a token is named for deletion ([498d822](https://github.com/perfectra1n/fjo/commit/498d82268db436565e8c59a604c3e0127ee0c685))
* say how the Actions commands differ from gh ([fa41451](https://github.com/perfectra1n/fjo/commit/fa41451a45bf436ebbbe011629aec0398f111407))
* say how to write brackets in a pattern, and what a failed print means ([889d62e](https://github.com/perfectra1n/fjo/commit/889d62e097238cd7535e5741908863cfdebdee18))
* say only once how user token delete reads digits ([78f1863](https://github.com/perfectra1n/fjo/commit/78f186346a7e4ecb953ca27925b8a02fc84e6f94))
* say what pr checks makes of a required check that has not reported ([62dee36](https://github.com/perfectra1n/fjo/commit/62dee3616942dcfb770354b23c90383113ccb342))
* say what to check when upgrading from 0.3.x ([a26ff79](https://github.com/perfectra1n/fjo/commit/a26ff7919b1019294e546fcff8075437cefeb8f2))
* say why a redirect to another server is refused ([51bd81e](https://github.com/perfectra1n/fjo/commit/51bd81e3f2924d61c54e75f7fd7338d48455509f))
* say why a redirect to another server is refused ([2dde92c](https://github.com/perfectra1n/fjo/commit/2dde92c78838e10bc6ffdb5f55736d3c716cde42))
* **user:** who is told why a primary address stays ([1967d60](https://github.com/perfectra1n/fjo/commit/1967d60e59410e1579bf74b44a84ad9854f54f1c))
* what quota groups refuse, and where an old name still leads ([37d385d](https://github.com/perfectra1n/fjo/commit/37d385d5309a867bafb7ea7bc5aa248dc96b9b2f))


### Styles

* **pr:** drop a needless conversion from a test ([1ea58a0](https://github.com/perfectra1n/fjo/commit/1ea58a099034c76b6ccea4931ab6ac211a1e7759))


### Tests

* **auth:** a password is sent once to a busy server ([5c4950c](https://github.com/perfectra1n/fjo/commit/5c4950cabb857ef1ee5fc79d151844a10cef7f7e))
* **auth:** no other server named in an answer sees a signature ([90744d2](https://github.com/perfectra1n/fjo/commit/90744d2b0bb33fa2132f14e4579b4eed9351d62f))
* **branch:** delete a branch with open pull requests only with --close-prs ([5d227b7](https://github.com/perfectra1n/fjo/commit/5d227b75c82628aa734e37fcbe91e09d94a32fae))
* **cli:** keep the drafts of the Actions tests in their own directory ([cf0f383](https://github.com/perfectra1n/fjo/commit/cf0f38359039c39bd4baef9d66af0a32cfc07883))
* **cli:** show a hostile tag through the latest release ([999c19f](https://github.com/perfectra1n/fjo/commit/999c19fbc2b177bd6a61acd275d72c60abbfdba8))
* **commit:** cover an unpushed HEAD and a short SHA beside a wrong checkout ([ff59031](https://github.com/perfectra1n/fjo/commit/ff590319bae4fdc72df4504c71e31a4ca7034e25))
* **completion:** give a debug build twice the time to answer a TAB ([3043216](https://github.com/perfectra1n/fjo/commit/30432161f5a8d972275bb4e07fec770f1ac9c122))
* **completion:** say why the new account commands complete no name ([3e06268](https://github.com/perfectra1n/fjo/commit/3e06268565f4fb7421abe3b5bc0c82586fe29b8c))
* count a group that runs by itself as a command that needs a live test ([a27cdfd](https://github.com/perfectra1n/fjo/commit/a27cdfdf534fa21c2cbaedc409e111f21b4dff61))
* expect the logins that only one of two entries has ([92d2930](https://github.com/perfectra1n/fjo/commit/92d2930d5278f91d62bfaf8ef721812d2ac63e4e))
* expect the marker's checksum and the doctor's advice on a refused token ([2021ebe](https://github.com/perfectra1n/fjo/commit/2021ebed25dc5b389511118f52e817c37866dbc0))
* expect unprotect to refuse a name in another case ([b478670](https://github.com/perfectra1n/fjo/commit/b478670089d1e55a25db76760c6edc46b69b2296))
* fail when a test leaves a file in the temporary directory ([698bb02](https://github.com/perfectra1n/fjo/commit/698bb024be58905bce7439e8cad5d7d6ca24951d))
* hold the issue, attachment and board commands to the rules on hosts and redirects ([ccc3fbd](https://github.com/perfectra1n/fjo/commit/ccc3fbd6681184f1288f7f7e45344aaddcbb26bc))
* **issue,pr:** cover the refusals that no test would have missed ([3874b26](https://github.com/perfectra1n/fjo/commit/3874b266c049c44021f004e3b4921e8f7ad5b97d))
* **issue:** refuse exclusive labels in every command that sets them ([2d739bb](https://github.com/perfectra1n/fjo/commit/2d739bbf4e4f15d77312e63319b80893c71890a1))
* **itest:** cover a branch that is really called heads/x ([b252a96](https://github.com/perfectra1n/fjo/commit/b252a968a0c133e00bac1c3e9f0a8bf3b8ebafdb))
* **itest:** delete a runner named like another's id, and read a range of a log ([91dba50](https://github.com/perfectra1n/fjo/commit/91dba5084cb044152f1136532f6a793dd59eb0f7))
* **itest:** drive runs, artifacts, runners and env files against Forgejo ([3d4286c](https://github.com/perfectra1n/fjo/commit/3d4286c87578fb7f5276d43184ea8e5297deab98))
* **itest:** expect the branch delete that pr merge names ([aa448f7](https://github.com/perfectra1n/fjo/commit/aa448f7f303a957a9c08b4c298f50ee7a86cda56))
* **itest:** expect the runner note to name fjo runner create ([7183178](https://github.com/perfectra1n/fjo/commit/7183178f0d3c3e1e707ae00f0051a41fe41ecfd8))
* **itest:** let the container listen on the port it is published as ([b94ffeb](https://github.com/perfectra1n/fjo/commit/b94ffeb9de38c3ac1b66e0310f868b3f90c63278))
* **itest:** search by a renamed and a private user, and a shared label ([07bc99f](https://github.com/perfectra1n/fjo/commit/07bc99f8a282dcebe7421390b169ea9aeb71a033))
* **itest:** wait for the merge check, and drop a pattern no name can have ([1391fc2](https://github.com/perfectra1n/fjo/commit/1391fc21e40f748c40833bcfed295c69599cd6ed))
* keep commands from matching the kinds of a 404 by hand ([4dc89c2](https://github.com/perfectra1n/fjo/commit/4dc89c2291d2dea9ac3b4ab09a960b98da3d214b))
* keep the drafts of the built fjo out of the machine's temporary directory ([122a0a3](https://github.com/perfectra1n/fjo/commit/122a0a3f14ff738aced929e854af1678d9e0137d))
* keep the repository of whoever runs the tests out of them ([507bb51](https://github.com/perfectra1n/fjo/commit/507bb51942ff3efac7c67befe76d484c63916ade))
* leave nothing of the live suite in the temporary directory ([4803f2b](https://github.com/perfectra1n/fjo/commit/4803f2bf7917ae2539607967fa89ac587c9f546b))
* **live:** cover a release behind the tag of its twin ([68e33ca](https://github.com/perfectra1n/fjo/commit/68e33ca76caf9c47c582359ed58a2e36027a7ae0))
* **live:** cover tags and labels that differ only in case ([2942c91](https://github.com/perfectra1n/fjo/commit/2942c919e5858b298598eabe78d86b0edd103acb))
* **notification:** run the inbox and --mark-read tests through fjo ([73bdc90](https://github.com/perfectra1n/fjo/commit/73bdc9065fe2bec77edf4e37aaa941ec064ced58))
* **pr:** answer a submitted review in the state it was sent ([c6b8154](https://github.com/perfectra1n/fjo/commit/c6b8154232c98f9dfc3a5ac00d2799bede56cda6))
* **pr:** cover each fill flag and a watch that starts during a restart ([0d57c86](https://github.com/perfectra1n/fjo/commit/0d57c866ef4dcc042c99483489752ebbca790fe1))
* **pr:** wait for the feed as for the notifications ([96e48d3](https://github.com/perfectra1n/fjo/commit/96e48d346285161e485b9dbcd7ccd28ee88b5a98))
* **quota:** a group refuses pushes and uploads that none of its rules covers ([2a99b90](https://github.com/perfectra1n/fjo/commit/2a99b90e8a17bf13c4b0486148a7dc1542768692))
* **quota:** a rule without subjects allows nothing, rather than limits nothing ([d6b368c](https://github.com/perfectra1n/fjo/commit/d6b368ccec4d11f2299faa78433782250c2c0094))
* **quota:** wait for the push whose size is read, not for two equal readings ([49057a2](https://github.com/perfectra1n/fjo/commit/49057a269c0372d3efce4aff66abf1af22230539))
* **repo:** cover what an import switched off and the merge-style check in the commands ([499d9aa](https://github.com/perfectra1n/fjo/commit/499d9aa7a993a21344926d879d8188c3f6c048fd))
* **run:** cover a clash inside an artifact and the --expect-head refusal ([87c7bd9](https://github.com/perfectra1n/fjo/commit/87c7bd9d472f175af55a9b7b02b44831e10ed9ba))
* **run:** cover a proxy's page before a run without jobs and after the logs ([2aba7f2](https://github.com/perfectra1n/fjo/commit/2aba7f2adca4f922b7fd0a3fb7e00b0948eab8f5))
* **run:** cover exit status with logs, a job rerun meanwhile, and a server without step ([c54e00b](https://github.com/perfectra1n/fjo/commit/c54e00b5d8d5a10338c3786c673dc27b83e009a1))
* **schema:** walk the command tree once, and ask each output flag in its own test ([6107de3](https://github.com/perfectra1n/fjo/commit/6107de3139cf7e4fcb2e0fa10449f70de976593b))
* **schema:** walk the command tree once, and ask each output flag in its own test ([7a9bdea](https://github.com/perfectra1n/fjo/commit/7a9bdeacf1584926aa98bf667c034e61b2b85bd6))
* split the replay server's issue routes out of its one match ([5057b04](https://github.com/perfectra1n/fjo/commit/5057b048ed81f6bb134678d0b72ec1724434cc45))
* take every variable of the caller's repository from git and fjo ([e778c67](https://github.com/perfectra1n/fjo/commit/e778c67318b44c1f7e28bfb0dcfbd2aebcbcf7c8))


### Build System

* raise the size budget to 16 MiB for the branch, tag and commit commands ([a0a98cc](https://github.com/perfectra1n/fjo/commit/a0a98cc07f53808aa26610ff84200a2c05dec9b9))
* raise the size budget to 18 MiB ([b78e5d7](https://github.com/perfectra1n/fjo/commit/b78e5d702f548ef21124b1e98490fe7ec85a5193))
* raise the size budget to 18 MiB ([e87e299](https://github.com/perfectra1n/fjo/commit/e87e2999a21a4cb8f95d5e77d9b56b98b14880cb))
* raise the size budget to 18 MiB for the login, connection and configuration commands ([37be261](https://github.com/perfectra1n/fjo/commit/37be261499d8094a7706c5255619633c6553e821))
* raise the size budget to 19 MiB for completion, doctor and the account commands ([ece6ab5](https://github.com/perfectra1n/fjo/commit/ece6ab5750480932cf07cee4ed427141d14d6752))
* raise the size budget to what the release measures ([e885c27](https://github.com/perfectra1n/fjo/commit/e885c2700508ace7a58e0d1db195e39032c2e124))
* record the size as the budget check measures it ([3ecd608](https://github.com/perfectra1n/fjo/commit/3ecd608aacb55098407efe9b1b629bc85fd78fd0))
* record what the binary measures with the pull request commands ([7514a55](https://github.com/perfectra1n/fjo/commit/7514a55378e2923b69cfd1e21855260d49f6d106))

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
