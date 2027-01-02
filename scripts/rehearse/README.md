# Rehearsals

Scripts that do a deployment owner's job on a throwaway copy of the
one-image stack, and check the result.

| Script | What it rehearses | Where it runs |
|---|---|---|
| `rotate.sh` | The runbooks of [howto-rotating-credentials.md](../../docs/howto-rotating-credentials.md) | CI, or a Linux host with Docker |
| `live-copy.sh` | An upgrade, on a copy of a live deployment | The deployment owner's computer |
| `kill-each-child.sh` | The supervisor starting a killed process again | A host with Docker |

`lib.sh` holds what `rotate.sh` and `live-copy.sh` share. `passkey.py` is a
software passkey.

## Credential rotation

The workflow is **Rehearse rotation**
(`.github/workflows/rehearse-rotation.yml`). It runs when the page, the
compose file, the Dockerfile, `make-secrets.sh` or a file of this folder
changes, and by hand:

```
gh workflow run rehearse-rotation.yml
gh workflow run rehearse-rotation.yml -f only=token-key
```

On a Linux host, with ports 8080 and 8081 free:

```
bash scripts/rehearse/rotate.sh
bash scripts/rehearse/rotate.sh --only token-key --keep
```

- `--only` takes the id the page's own links use.
- `--keep` leaves the stack up. The last line says how to reach it.

**What it does.** It makes secrets with `make-secrets.sh`, starts
`docker/compose.one.yml`, signs up an admin, and applies a small program.
Then it goes through the page's runbooks in order. All of them use 1 stack,
so a failure can make a later one fail. Run that one alone to tell.

**Reading the output.**

| Line | Means |
|---|---|
| `  $ ...` | A command, as the page gives it, with its placeholders filled in |
| `  \| ...` | What it printed. Keys and tokens are shown as `[cut]` |
| `  checked: ...` | Something that held |
| `CHECK: ...` | What did not hold. The runbook stops there |

The table at the end, also on the run's summary page, has 1 line for each
runbook:

- `PASS`: every command in its code blocks ran, and its checks held.
- `FAIL`: the reason is on the line. The output above it has the command.
- `SKIPPED`: it needs something this stack does not have, or the page gives
  nothing to run.

After a failure the stack's logs are on the run as `rehearse-rotation-logs`.

**When the page changes.** `page.py` reads the commands from the page and
knows each by a piece of its text.

- A command that is reworded beyond that piece, a new one in a code block,
  and a new runbook each fail the run until `rotate.sh` has them.
- A placeholder on the page is `<words>`, or `m_...` and `p_...` for an id.
  One with no value given to it fails the run.
- To add a runbook, write `rehearse_<its id>` in `rotate.sh`, with `_` for
  `-`, and take its line out of `not_yet`.
