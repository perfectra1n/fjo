# Exit codes

    0    success, including an empty list, a --dry-run that stopped at a write, and a
         stream (notification watch) that reached its --timeout after a check that
         answered (one whose latest checks were failing exits with that failure's code)
    1    the command failed, including a failed check (pr checks, commit status,
         doctor), failed CI (ci), a run of another commit than run watch --expect-head
         names, or a change that Forgejo answered with success and did not make; or the
         answer is no (user star --check, user watch --check)
    2    usage error: an unknown command or flag, a missing or invalid argument, or a
         combination that cannot work (--csv with --jq, --page on a command without pages)
    3    a newer release is available (upgrade --check); nothing failed
    4    authentication or authorization is missing or was rejected
    5    not found
    6    network or transport failure
    7    server error (5xx)
    8    no result yet: rate limited, checks or CI still pending, a check the base branch
         requires not reported yet or `pr checks --timeout` reached, a run still going at the
         --timeout of a wait (run watch, a --follow), no CI run appeared before
         `ci watch --appear-timeout`, or `notification watch` reached its --timeout before
         any check answered; wait and retry
    130  interrupted with Ctrl-C, also at a prompt

`fjo status` prints the sections it could read and exits with the code of the first one it
could not. 0, 1, 2 and 4 match `gh`. An empty list is success, so `if fjo pr list …` tests
reachability rather than emptiness. With `FJO_ERROR_FORMAT=json` the same code is in
the `code` field of the JSON on stderr (see `fjo help environment`).
