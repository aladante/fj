# Exit codes

`fj` keeps command success at `0` and uses stable non-zero exit codes for failure classes that scripts commonly need to branch on. Clap usage errors keep clap's own exit code.

| Code | Class | Meaning |
| ---: | --- | --- |
| 1 | Generic failure | Any failure that does not match a more specific class. |
| 3 | Not found | Forgejo returned HTTP 404 for the requested resource. |
| 4 | Auth or forbidden | Authentication failed or Forgejo returned HTTP 401/403. |
| 5 | Rate limit or transient | Forgejo returned HTTP 429 or a 5xx server error. |
| 6 | Wait timed out | `fj pr checks --watch` reached `--timeout` with checks still pending. |
| 7 | No checks | `fj pr checks --watch` saw no check on the head commit within `--grace`. |

For HTTP 403, 404, 409, 422, and 429, normal error output starts with a short human-readable headline and avoids raw `/api/v1` URLs (409 and 422 include the server's own conflict or validation message). Conflicts (409) and validation errors (422) keep the generic exit code `1`: they are request problems, not the not-found, auth, or transient classes above. Use `--debug` or `FJ_DEBUG=1` to include the underlying API error chain with the full request URL.

## `fj pr checks --watch`

`fj pr checks N --watch` polls the pull request's head commit until its checks settle.

| Code | `outcome` in `--json` | When |
| ---: | --- | --- |
| 0 | `success` | Every check passed, and no new run or status appeared for `--grace`. |
| 1 | `failed` | A check failed, was cancelled, timed out, or its run could not queue. The wait ends on the first one (fail-fast is always on, unlike `gh`). |
| 6 | `timeout` | `--timeout` (default `30m`) passed with checks still pending. |
| 7 | `no_checks` | No check appeared within `--grace` (default `2m`). |
| 3, 4 | `error` | The pull request or repository was not found, or the token was refused. |

Exit `1` is also fj's generic error code, kept for `gh` parity. Scripts that need to tell a failed check from fj itself failing read the `outcome` field of `--json`, which is printed on every exit path, errors included.

What counts as a check:

- Every job of the newest Actions run per workflow and event on the head commit. A run superseded by a newer one for the same workflow (for example one cancelled by `concurrency`) does not count.
- Jobs are counted by id, so matrix legs that share a name are separate checks. A rerun job (Forgejo reruns in place) counts by its latest attempt.
- Skipped jobs count as passing, and the summary says how many there were. So do commit statuses in the `warning` state.
- A run with no jobs counts as one check, so a workflow that fails before any job is queued fails the wait.
- Commit statuses posted by anything other than this repository's Actions (external CI) count too. They have no run, so their run fields are shown as missing, never guessed. When the Actions runs cannot be read (404 or 403), every commit status counts instead.

When a pass counts:

- A failure ends the wait at once, but a pass waits until the head has been watched for `--grace` and no new run or status has appeared for `--grace`. Forgejo creates a pull request's runs after its test merge, so under `on: [push, pull_request]` the push run can be green before the pull_request runs exist. A pass therefore takes at least `--grace` (default `2m`), even on a pull request that is already green.
- If not every run for the commit could be read (more than four pages of 50, or a server that ignores the commit filter), the wait never reports a pass. It ends in failure or timeout, with a note.

Every exit path prints each check's status, name, run number and elapsed time, plus plain-words notes: a head that moved during the wait (the wait restarts and reports the commit it finally judged), jobs that never left `waiting` because no runner matched, a run waiting for approval, or workflow files that exist but started nothing for this commit (branch or path filters). `--json` carries the same data, with `head_sha`, `run_id` (the API id), `run_number` (what `fj run view` takes) and `elapsed_seconds` per check.

Server errors (5xx), rate limits, network failures, a body that is markup rather than JSON (a proxy's error page) and a lost later page of the run list while polling are retried with backoff until the timeout and never end the wait with exit `5`. Only not-found (`3`), auth (`4`) and JSON that does not fit the expected shape (`1`, a schema mismatch no retry fixes) end it early. `--timeout` must be longer than `--grace`, or the command exits `2` with a usage error. Progress lines go to stderr when the counts change, never a spinner, and not at all with `--json`.
