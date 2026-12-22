# grove

`grove` manages git repos laid out as a **repo dir** that holds a main checkout plus linked
worktrees, optionally grouped under a **repos root**. It creates, lists, merges and removes
worktrees with stable numeric **slots**, WIP-saves uncommitted work instead of losing it, refuses
to touch anything another process is using, and plugs into Claude Code as its
`WorktreeCreate`/`WorktreeRemove` hook so agent worktrees land in the same layout.

grove shells out to the `git` CLI (2.38 or newer; 2.48 or newer for repos that use relative
worktree paths) and runs on Windows, Linux and macOS.

## Install

Needs Rust 1.89 or newer (`rustup update stable`) and the `git` CLI:

```sh
cargo install --locked --git https://github.com/Rose-Vibe/grove-worktree-manager
```

This puts `grove` in `~/.cargo/bin`. Run the same command again to update.

Or download a binary from the [releases page](https://github.com/Rose-Vibe/grove-worktree-manager/releases)
and put it on your `PATH`.

## Layout

```
<root>\                          optional; marked by grove.root.toml (here or in an ancestor)
  <repo>\                        the repo dir; marked by grove.repo.toml (required, may be empty)
    grove.repo.toml
    <repo>\                      main checkout; same name as the repo dir unless repo.main says otherwise
    worktrees\<name>\            linked worktrees
    agent-docs\, secrets\, ...   anything else; grove ignores it
```

- A repo dir works on its own; the root is optional.
- `grove.root.toml` may sit above the repos dir: `C:\Work\grove.root.toml` with `repos = "repos"`
  makes `C:\Work\repos` the root. A repo belongs to a root only if its repo dir is an immediate
  child of the repos dir.
- Worktrees outside the worktrees dir (e.g. Claude Code's default `.claude\worktrees\x`) are
  **foreign**: `ls` shows them, `prune` never touches them, and `wt rm` removes them only by
  explicit path.

### Discovery

grove walks up from the current directory (or from `--repo <path>` / `--root <path>`):

- **Repo:** the nearest ancestor containing a trusted `grove.repo.toml`. From a foreign worktree, grove
  finds the main checkout through `git rev-parse --git-common-dir` and walks up from there.
- **Root:** the nearest ancestor containing a trusted `grove.root.toml`.
- **Current checkout:** whichever checkout the current directory is in. It is the default target
  of `wt` commands that take an optional name.

Config files that aren't [trusted](#trust) are skipped, and the walk goes on above them.

Repo selection for `wt` commands, first match wins:

1. `--repo <path>`: an existing path, walked up from.
2. `--repo <name>`: `<root>\<name>`, when a root was found.
3. The repo containing the current directory.

## Configuration

`grove config [--json]` prints the resolved settings and which file each value came from.

Settings merge **repo file → root file → built-in default**. Lists replace rather than merge, except
hook lists (see [Hooks](#hooks)). Unknown keys are errors.

```toml
# grove.root.toml only
repos = "repos"                 # repos dir, relative to this file. Default "."
trust-repos = "untracked"       # "always" | "untracked" | "never"; see Trust. Default "untracked"

# both files
[repo]
main = "my-repo"                # repo file only. Default: the repo dir's name
worktrees-dir = "worktrees"     # default "worktrees"
relative-paths = false          # default false; reserved (grove creates absolute worktree links)

[branch]
format = "me/{name}"            # new branch name for worktree <name>. Default "{name}"
base = "develop"                # repo file only. Default: unset (the cascade below)
fetch = true                    # fetch the remote before resolving the base. Default true
remote = "origin"               # default "origin"
auto-delete = "created"         # "created" | "never". Default "created"

[worktree]
include = ["CLAUDE.local.md", ".claude/settings.local.json"]   # this is the default

[wip]
branch = "wip/{branch}"         # default "wip/{branch}"

[prune]
min-age = "10m"                 # default "10m"; units s, m, h, d, w (e.g. "1h30m"); "0" disables

[merge]
mode = "ff-only"                # "ff-only" | "merge". Default "ff-only"
remove = true                   # remove the worktree and its branch after merging. Default true

[hooks]
inherit = true                  # repo file: also run the root's hooks, root first. Default true
before-worktree-create = []     # all eight hook lists default to []
after-worktree-create = []
before-worktree-remove = []
after-worktree-remove = []
before-repo-rename = []
after-repo-rename = []
before-repo-remove = []
after-repo-remove = []
shell = ["sh", "-c"]            # for string hooks. Default: sh -c (on Windows, Git's usr\bin\sh.exe)
```

Key details:

- **`branch.base`** is the first step of the base cascade used by `wt new` and the Claude hook.
  The full cascade, after an optional `git fetch <remote>`:
  1. `--base <ref>`
  2. `branch.base`
  3. `refs/remotes/<remote>/HEAD`
  4. `git ls-remote --symref` (only if the fetch ran), then `init.defaultBranch`, then `main`, then `master`
  5. the branch of the checkout you ran grove from

  For a branch name, grove prefers `<remote>/<name>` when it exists, and warns if the local branch
  has commits the remote one lacks. With no remote the fetch is
  skipped, and a failed fetch warns and falls back to local refs.
- **`branch.auto-delete = "created"`** deletes a worktree's branch on removal only if grove
  created it (`git config branch.<b>.grove-created true`), it's merged, and no other worktree has
  it checked out. The delete is compare-and-swap against the commit checked for merging, so a
  branch that moved in the meantime is kept. `wip/` branches (and any matching `wip.branch`'s
  prefix) are never deleted.
- **`worktree.include`** entries are copied from the main checkout into each new worktree when
  missing there: files and dirs, relative paths only, links skipped. If neither file sets
  `include`, a legacy `worktree-include` file in the repo dir (one path per line, `#` comments) is
  used instead.
- **`wip.branch`**: `{branch}` is the worktree's branch, or `detached-<name>` for a detached HEAD.
- **`prune.min-age`**: worktrees younger than this are never pruned. Age comes from
  `<admin dir>\grove-created-at`, or the admin dir's mtime.

## Trust

Config files can run commands (see [Hooks](#hooks)), so a `grove.repo.toml` or `grove.root.toml`
that came with someone else's repo has no effect until you approve it. grove ignores an untrusted
file completely, as if it weren't there.

**By default a config file is trusted when git doesn't track it.** That covers files you or grove
wrote in a repo dir or root. A clone only brings tracked files, so those need approval. If git can't
tell, the file counts as tracked.

In the root file, `trust-repos` changes this for the repo files of that root's own repo dirs:

| `trust-repos` | Repo files used without asking |
|---|---|
| `"always"` | all of them; for a root whose repo configs your team commits |
| `"untracked"` | those git doesn't track (default) |
| `"never"` | none, except files grove itself writes |

It doesn't reach config files inside the checkouts, and root files always use the default rule.

For any other file, `wt` and `repo` commands show its hooks and the repo's remotes, then ask:

- **No** (default): ignore this file from now on, whatever it contains.
- **Yes**: use it, and ask again if its contents change.
- **Forever**: use it even if its contents change.

Answers are saved per path in `trust.json`, next to [`hook.log`](#claude-code-integration), so a
renamed or moved repo asks again. A saved No also overrides `trust-repos`.

Without a terminal, with `--non-interactive`, and in read-only commands and Claude Code hooks, grove
doesn't ask. It warns, prints the command that approves the file, and carries on without it.

```sh
grove trust [path]                          # show a config file (or a dir's) and ask, even if answered before
grove trust [path] --trust trust-contents   # save an answer without asking: deny, trust-contents, trust-forever
grove wt new feat --trust trust-contents    # use untrusted files for this run only; saves nothing
grove wt new feat --trust deny              # ignore them for this run only
```

- Approval covers the config file, not the scripts its hooks call. A hook that runs
  `scripts/setup.sh` runs whatever that script contains at the time.
- Only git is checked. A config file from an unpacked archive, or from another version control
  system, counts as untracked and is trusted.

## Commands

Global flags: `--json`, `--root <path>`, `--repo <name|path>`, `--trust <level>`,
`--non-interactive`, `-q`, `-v`.

Human output goes to stderr. `ls`, `path`, `slot` and the commands that create something print
their result on stdout, so they compose with `cd` and scripts. `--json` prints one JSON document
on stdout.

### Read-only

```sh
grove ls                       # repos under the root, or the current repo: slot, name, branch, flags
grove ls --merged-full         # also run the slower merged rules
grove path                     # current checkout
grove path my-repo             # the repo dir
grove path my-repo/            # main checkout (also my-repo/0)
grove path my-repo/feat        # a worktree by name, or by slot: my-repo/3
grove slot [feat]              # a worktree's slot, assigning one if it has none
grove config [--json]
grove completions powershell   # bash, zsh, fish, elvish, powershell
```

`ls` flags: `main`, `foreign`, `dirty:N`, `merged(<rule>)`, `locked` / `locked(live)` /
`locked(stale)`, an in-progress op (`rebase`, `merge`, `bisect`, ...), `prunable`, `broken`,
`wip-branch`.

### Worktrees: `grove wt` (alias of `grove worktree`)

```sh
cd (grove wt new feat)                 # branch per branch.format, base per the cascade
grove wt new feat --base origin/release --no-fetch
grove wt new spike --branch me/odd-name
grove wt checkout me/existing          # existing local or remote branch; name = branch minus the format prefix
grove wt checkout fix --name fix2
grove wt rm feat                       # refuses uncommitted work
grove wt rm feat --wip                 # WIP-commit to wip/<branch>, then remove
grove wt rm --force                    # the worktree you're in; discards changes
grove wt rm C:\elsewhere\foreign-wt    # foreign worktrees by path only
grove wt merge [feat]                  # into its base (grove-base, else main's branch); then remove
grove wt merge feat --merge --keep     # merge commit; keep worktree and branch
grove wt merge feat --into release
grove wt prune                         # remove merged worktrees (prints the plan; see below)
grove wt prune --min-age 1h            # override prune.min-age for this run
grove wt rm feat --dry-run             # show the verdict and reasons; exit 4 if it would be refused
grove wt lock feat                     # reason "grove: locked"; blocks until unlocked
grove wt lock feat --reason "demo"     # any reason; also never goes stale
grove wt lock feat --pid 1234          # "grove pid 1234: locked"; stale once pid 1234 exits
grove wt unlock feat
```

Worktree names are one path component matching `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`. They can't
contain `..`, end in `.` or `.lock`, be a Windows device name, or yield an invalid branch name.
Names are compared case-insensitively.

`wt merge` refuses a dirty or mid-operation worktree, and a dirty checkout of the target branch.
If the target is checked out, it runs `git merge --ff-only` (or `--no-ff` with `--merge`) there.
If not, it fast-forwards the ref directly (`--merge` needs a checkout). A failed merge-mode merge
is aborted. There is no fetch or push. Unless `--keep` or `merge.remove = false`, the worktree is
checked for removal before merging (if that would be refused, nothing is merged) and checked again
when it is removed after the merge.

### Repos: `grove repo`

```sh
grove repo init [path]           # write grove.repo.toml into an existing repo dir (idempotent)
grove repo init --all            # every <child>\<child>\.git under the root
grove repo init-root [path] --repos repos
grove repo clone https://example.com/x/tool.git [name]   # <root>\tool\tool + grove.repo.toml
grove repo create scratch        # git init -b <init.defaultBranch or main>
grove repo rename new-name       # rename the repo dir (and the main checkout if named after it)
grove repo rename                # = --match-remote: use the remote URL's basename
grove repo rename --all          # every repo whose dir doesn't match its remote
grove repo remove old-thing      # delete a whole repo dir (always plans and confirms)
grove repo prune                 # wt prune across every repo
```

`repo rename` runs `git worktree repair` afterwards so worktree links follow the move. Renames
retry briefly while Windows reports the dir in use, and roll back the inner rename if the outer one
fails. It refuses before any hook runs if the new name is taken next to the repo dir or, when the
main checkout is renamed too, inside it.

`repo remove` is blocked by a live or pid-less lock on any worktree, even with `--force`, and
unless you pass `--force` by any of:
- uncommitted work
- unpushed commits (`git log --all --not --remotes`), or no remote at all
- an in-progress op
- a checkout whose `.git` link is broken
- a worktree registered outside the repo dir
- initialized submodules in any checkout (their own unpushed work isn't checked)
- a nested git repo in any checkout (ignored or not) that isn't a registered worktree or a
  submodule
- any repo-dir content besides the checkouts and `grove.repo.toml`, which the plan lists

The plan also shows, without blocking, each checkout's count of ignored files (deleted with it) and
any worktrees nested inside other checkouts.

## Safety model

### Dispositions

Removal has two independent axes. The first is the **disposition**: what happens to uncommitted
work. The default refuses, `--wip` saves it to `wip/<branch>`, and `--force` discards it. `--wip`
and `--force` conflict. Every matching row applies, and any "block" or "keep" wins over "remove".

| Condition | default | `--wip` | `--force` |
|---|---|---|---|
| uncommitted or untracked changes (including edited skip-worktree or assume-unchanged files) | block | WIP, remove | discard |
| in-progress merge/rebase/cherry-pick/revert/am/bisect | block | block | remove |
| another registered worktree inside it | block | block | block |
| a nested git repo that isn't a submodule (even if ignored) | block | block | discard |
| initialized submodules | block | block | discard |
| WIP would change a gitlink (checked before the hooks, and again when saving) | | block | |
| **live** lock (reason names a running pid) | block | block | block |
| stale lock (reason names a pid that exited) | remove | remove | remove |
| lock without a pid | block | block | block |
| not merged (prune only) | keep | WIP if dirty, remove | **keep** |
| younger than `prune.min-age` (prune only) | keep | keep | keep |
| dir missing (prunable) | unregister | unregister | unregister |
| detached HEAD on no branch | block | pin to `wip/detached-<name>`, remove | `wt rm --force` only; prune keeps |
| `.git` file gone ("needs repair") | `wt rm <name>` repairs, then re-checks; prune and dry runs keep it | same | same; `wt rm --force <name>` deletes it if repair fails |
| `.git` link otherwise broken | block | block | `wt rm --force <name>` only |
| foreign worktree | never pruned | never pruned | never pruned |
| main checkout | never | never | never |

- A nested `.git` *file* whose `gitdir:` target doesn't exist isn't a repo and doesn't block. Wally
  and other package managers vendor submodule checkouts with such files.
- `prune --force` never discards unmerged work; that takes `wt rm --force <name>`.
- Removing a worktree never deletes an unmerged branch.
- WIP commits use a temporary index. The worktree, its index and HEAD are untouched, no commit
  hooks run, and ignored files are not saved. An existing `wip/` branch keeps its history.
- **Merged** means the branch is in its base (`grove-base`, else the main checkout's branch, else
  `<remote>/HEAD`, checked against `origin/<base>` too). The first matching rule is reported:
  1. ancestor
  2. no net changes
  3. clean merge-tree
  4. patch-equivalent (`git cherry`)
  Branches and bases are compared by full refname, so a tag with a branch's name can't make it
  look merged.
- Status always counts untracked files and submodule changes, whatever `status.showUntrackedFiles`
  or `diff.ignoreSubmodules` say.
- Status also counts edits `git status` hides: a skip-worktree or assume-unchanged file that exists
  on disk and differs from its index entry (compared with `git hash-object`, so autocrlf and
  `.gitattributes` filters apply). Flagged files absent from disk, e.g. outside a sparse checkout,
  don't count. `--wip` saves these edits too; the worktree's own index keeps its flags. A
  flagged file committed with CRLF line endings reads as edited under `core.autocrlf` even when it
  isn't, since the clean filter converts it to LF before hashing; `--wip` or `--force` gets past
  it.
- These checks and the WIP staging run with `core.fsmonitor=false`, so a stale fsmonitor daemon
  can't hide changes.
- Repair only happens while actually removing an explicit `wt rm <name>` target whose dir has no
  `.git` at all. `git worktree repair` binds whatever is in the dir, so dry runs and plans never run
  it.
- Junctions and symlinks inside a worktree are unlinked before deletion; their targets are never
  touched.
- Before removing anything, grove claims the worktree with
  `git worktree lock --reason "grove pid <pid>: removing"` (under `<git common dir>\grove-claim.lock`,
  and checking the lock file holds its reason afterwards), then re-checks it. Concurrent removals
  and agents therefore can't race it. The claim lock is separate from `grove.lock`, so a removal
  never waits for a slow `wt new`.
- When either lock file is held by another grove process, grove prints
  `waiting for <lock file> (held by another grove process)` and waits.
- The nested-repo search walks the whole worktree, ignored dirs included, without following links
  or junctions. Other reparse points, such as OneDrive placeholders, are searched like plain dirs,
  since deletion goes through them too. It runs outside both locks. If a dir can't be read, only
  that worktree is blocked (prune keeps it), with the error in the reason. Under the default
  disposition and `--wip`, it runs again after the before-worktree-remove hooks, and `wt merge`
  runs it again after merging.
- Right before `git worktree remove`, after the before-worktree-remove hooks and any WIP commit,
  grove re-reads the status and HEAD. If either changed since the check (or the status since the
  WIP commit), nothing is removed and the command exits 1. Under `--wip`, new commits on the
  branch the worktree had checked out are allowed, since that branch keeps them (and an unmerged
  branch is never deleted). A detached HEAD that moved always aborts. `--force` skips this.

### Confirmation

Multi-target operations (`wt prune`, `repo prune`, `repo rename --all`) and `repo remove` take
the plan and confirm route:

- no flag: print the plan and a confirm token; exit 3
- `--dry-run`: print the plan and token; exit 0
- `--confirm <token>`: run only if the plan, recomputed now, hashes to the same token; otherwise
  print the new plan and exit 3
- `--yes`: run without confirmation

The token covers each target's path, HEAD, status fingerprint, action and disposition. Any change
since the dry run invalidates it. Each target is re-checked right before acting; one that changed
is skipped and reported, with exit 1.

Single explicit targets (`wt rm <name>`, `wt merge`, `repo rename <new>`) run immediately.
`--dry-run` still works there.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | ok |
| 1 | error (including a target that changed after it was checked), or any hook failed |
| 2 | usage error |
| 3 | needs confirmation |
| 4 | blocked (a single target was refused) |

### Lock reporting

Whenever a lock blocks or keeps a worktree, grove prints (and `--json` carries):
- the worktree path
- the lock file (`<admin dir>\locked`)
- the reason, verbatim
- the pid in it and whether it is running
- the exact unlock command (`git -C <main> worktree unlock <path>`, and `grove wt unlock <name>`
  for non-foreign worktrees)

A pid is read only from reasons in grove's own format, `grove pid <N>: <what>` (what
`grove wt lock --pid N` writes). Any other reason, even one mentioning a pid, counts as a lock
without a pid.

Such locks never go stale. Locks written by other tools in an older style (for example
`claude agent pid 1234`) therefore block `wt rm`, prune and `repo remove` even after that process
has exited, until someone unlocks them by hand. Check that nothing still uses the worktree, then
run `grove wt unlock <name>` or `git -C <main> worktree unlock <path>` (both are printed in the
lock report).

## Hooks

```toml
[hooks]
after-worktree-create = [
  "npm ci",                                  # a string runs through hooks.shell
  ["node", "scripts/setup.js", "--fast"],    # an array runs as argv, no shell
]
shell = ["powershell", "-NoProfile", "-Command"]
```

| Event | cwd | When |
|---|---|---|
| `before-worktree-create` | repo dir | before anything; no slot yet |
| `after-worktree-create` | the new worktree | after includes are copied; slot set |
| `before-worktree-remove` | the worktree | before WIP, unlink and remove |
| `after-worktree-remove` | repo dir | the worktree is gone |
| `before-repo-rename` | root (or the repo dir's parent) | before anything moves |
| `after-repo-rename` | the renamed repo dir | after the repair |
| `before-repo-remove` | root (or parent) | |
| `after-repo-remove` | root (or parent) | |

- Hooks run only from [trusted](#trust) config files.
- **Before** hooks run in order. The first non-zero exit aborts the operation, and later before
  hooks don't run.
- **After** hooks all run. Failures are reported and grove exits 1, but nothing is undone.
- `wt merge` and `prune` fire the remove events for each worktree they remove. `--no-hooks`
  skips all hooks.
- **Lists:** with `inherit = true` the root's hooks run first, then the repo's.
- **I/O:** stdin is empty. Hook stdout and stderr both go to grove's stderr, so grove's stdout
  stays clean.
- **Argv form:** argv[0] is looked up on `PATH` (with `PATHEXT` on Windows, so `npm` finds
  `npm.cmd`).
- **Shell:** the default on Windows is Git's `usr\bin\sh.exe`, found via `git --exec-path`. Its
  `usr\bin` is prepended to the hook's `PATH`.

Environment variables:

| Variable | Set for |
|---|---|
| `GROVE_EVENT` | all |
| `GROVE_ROOT` | all; empty without a root |
| `GROVE_REPO`, `GROVE_REPO_DIR`, `GROVE_MAIN` | all |
| `GROVE_WORKTREE`, `GROVE_WORKTREE_NAME`, `GROVE_BRANCH`, `GROVE_SLOT` | worktree events |
| `GROVE_DISPOSITION` (`none`, `wip`, `force`) | remove events |
| `GROVE_WIP_BRANCH` | `after-worktree-remove`, when a WIP commit was made |
| `GROVE_OLD_NAME`, `GROVE_NEW_NAME`, `GROVE_OLD_REPO_DIR`, `GROVE_NEW_REPO_DIR` | rename events |

### Slots

Every checkout has a slot: 0 for the main checkout, and the lowest free integer from 1 for each
linked worktree. Use them to give parallel checkouts distinct ports, databases or emulator
instances. For example, an `after-worktree-create` hook can write `PORT=$((3000 + GROVE_SLOT))`
into an env file, or you can read the slot with `grove slot`.

- Slots live in `<admin dir>\grove-slot`, so git moves them with the worktree and frees them when
  the worktree goes away, even if git or another tool removed it.
- Allocation happens under an exclusive file lock (`<git common dir>\grove.lock`), so concurrent
  creations never share a slot.
- Worktrees made outside grove get a slot lazily, when `grove slot` or a hook asks.
- If two worktrees claim the same slot (e.g. a copied admin dir), the older one keeps it.

## Claude Code integration

grove can replace Claude Code's own worktree creation, so `--worktree` sessions, `EnterWorktree`,
subagents with `isolation: worktree` and background sessions all get worktrees in your layout,
with your branch format, includes, hooks and slots. Add to `~/.claude/settings.json`:

```json
{
  "hooks": {
    "WorktreeCreate": [
      { "hooks": [{ "type": "command", "command": "grove hook worktree-create", "timeout": 600 }] }
    ],
    "WorktreeRemove": [
      { "hooks": [{ "type": "command", "command": "grove hook worktree-remove" }] }
    ]
  }
}
```

Use an absolute path (forward slashes on Windows, e.g. `C:/bin/grove.exe`) if `grove` isn't on
the `PATH` Claude Code's hook shell sees.

**`grove hook worktree-create`** reads Claude's JSON (`name`, `cwd`, `session_id`, ...) and
discovers from `cwd`:
- **In a grove repo:** it creates `worktrees\<name>` as `wt new` would.
- **In a git repo without grove config:** it creates `<main checkout>\.claude\worktrees\<name>` on
  branch `worktree-<name>` from the current HEAD, like Claude's default.
- **Anywhere else:** it fails, telling you to create the worktree with `grove wt new` and hand the
  agent its path.

Its stdout is only the worktree's canonical path; everything else goes to stderr.

It never asks about [untrusted](#trust) config files. It warns, notes them in `hook.log`, and creates
the worktree without them. The warning tells agents to ask you before approving a file.

Claude Code doesn't lock worktrees a hook creates. So grove creates each one locked with the
reason `grove pid <P>: claude worktree <session_id>`, where P is the Claude Code process. `prune` then
leaves a live agent's worktree alone, and cleans it up once that session has exited and the
worktree is merged.

**`grove hook worktree-remove`** reads `worktree_path` and removes the worktree with `--wip`, since
Claude has already asked you before calling it, and a WIP commit loses nothing.
- A lock held by any process in grove's ancestor chain (i.e. the Claude session asking) counts as
  stale. This exception applies in hook mode only. The walk up the chain stops at a parent that
  started after its child, i.e. a pid reused after the real parent exited (Windows and Linux).
- It exits 0 once the worktree is gone, and 4 if something blocks it, e.g. another live agent's
  lock.
- On Windows, Claude runs the hook from inside the worktree, so that dir can't be deleted until
  the hook's shell exits. grove deletes the contents and the registration. A small background
  `grove hook cleanup-dir` then removes the empty dir a moment later.

Claude Code never fires `WorktreeRemove` for subagent or workflow worktrees, so run
`grove wt prune` / `grove repo prune` after agent pipelines.

Every hook call appends one line to `%LOCALAPPDATA%\grove\hook.log` (elsewhere
`$XDG_STATE_HOME/grove/hook.log`, default `~/.local/state/grove/hook.log`): the outcome, session,
cwd, the stdin keys and what grove did.

To try it without touching your settings, combine `--setting-sources project,local` with
`--settings <file>`. Hooks from `--settings` are added to your user settings' hooks rather than
replacing them.

### Example: keep Claude Code state across `repo rename` (untested)

Claude Code keys per-project state by absolute path. Transcripts and memory live in
`~\.claude\projects\<key>`, where `<key>` is the path with every non-alphanumeric character
replaced by `-`. Settings and trust live under `projects` in `~\.claude.json`. A rename orphans
both.

This is an **example and untested**. Back up `~\.claude` and `~\.claude.json` before relying on it,
and close Claude Code sessions first (it rewrites `~\.claude.json`).

```toml
# grove.root.toml
[hooks]
before-repo-rename = [["powershell", "-NoProfile", "-Command",
  "if (Get-Process claude -ErrorAction SilentlyContinue) { Write-Error 'close Claude Code first'; exit 1 }"]]
after-repo-rename = [["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass",
  "-File", "C:/bin/grove-claude-rename.ps1"]]
```

```powershell
# grove-claude-rename.ps1 -- EXAMPLE, UNTESTED.
# Moves Claude Code project state after `grove repo rename`.
$ErrorActionPreference = 'Stop'
$oldDir = $env:GROVE_OLD_REPO_DIR.TrimEnd('\')
$newDir = $env:GROVE_NEW_REPO_DIR.TrimEnd('\')
$newMain = $env:GROVE_MAIN.TrimEnd('\')
# The main checkout is renamed along with the repo dir only when it was named after it.
$mainLeaf = Split-Path $newMain -Leaf
$oldMain = if ($mainLeaf -eq $env:GROVE_NEW_NAME) { Join-Path $oldDir $env:GROVE_OLD_NAME } else { Join-Path $oldDir $mainLeaf }

function Get-Key([string]$path) { $path -replace '[^A-Za-z0-9]', '-' }

# Maps an old path (or key) prefix to the new one; checks the main checkout first.
$pairs = @(@($oldMain, $newMain), @($oldDir, $newDir))
function Convert-Prefix([string]$value, [scriptblock]$norm) {
  foreach ($p in $pairs) {
    $from = & $norm $p[0]; $to = & $norm $p[1]
    if ($value -eq $from -or $value.StartsWith($from + (& $norm '\'))) { return $to + $value.Substring($from.Length) }
  }
  return $null
}

# 1. ~\.claude\projects\<key>
$projects = Join-Path $env:USERPROFILE '.claude\projects'
if (Test-Path $projects) {
  foreach ($d in Get-ChildItem $projects -Directory) {
    $new = Convert-Prefix $d.Name { param($s) Get-Key $s }
    if ($new -and $new -ne $d.Name) {
      $target = Join-Path $projects $new
      if (Test-Path $target) { Write-Warning "skipping $($d.Name): $new exists"; continue }
      Rename-Item $d.FullName $new
      Write-Host "moved projects\$($d.Name) -> $new"
    }
  }
}

# 2. ~\.claude.json "projects" keys (stored with forward slashes)
$jsonPath = Join-Path $env:USERPROFILE '.claude.json'
if (Test-Path $jsonPath) {
  Copy-Item $jsonPath "$jsonPath.grove-bak" -Force
  $json = Get-Content $jsonPath -Raw | ConvertFrom-Json
  if ($json.projects) {
    $renamed = [ordered]@{}
    foreach ($prop in $json.projects.PSObject.Properties) {
      $new = Convert-Prefix $prop.Name { param($s) $s.Replace('\', '/') }
      $renamed[$(if ($new) { $new } else { $prop.Name })] = $prop.Value
    }
    $json.projects = [pscustomobject]$renamed
    $json | ConvertTo-Json -Depth 100 | Set-Content $jsonPath -Encoding utf8
  }
}
```

## Adopting grove in an existing setup

grove only adds state of its own: config files, `grove-*` files in worktree admin dirs, and
`branch.<b>.grove-*` git config. So it can run alongside another worktree tool on the same repos
and take over gradually:

1. Write `grove.root.toml` (e.g. `repos = "repos"` and your `branch.format`), then run
   `grove repo init --all` to add `grove.repo.toml` to each existing repo dir.
2. Move per-repo copy lists into `[worktree].include`. A legacy `worktree-include` file is still
   read when no `include` is configured.
3. Point Claude Code's `WorktreeCreate` hook at `grove hook worktree-create` and add
   `WorktreeRemove`, replacing any previous hook. Test first with `--setting-sources` and
   `--settings` as above.
4. Existing branches lack `grove-created`, so grove never auto-deletes them. Check
   `grove ls` and `grove wt prune --dry-run` before the first real prune.
5. Retire the old tool once nothing depends on it.

## Releasing

- **By hand:** merge a PR that sets the new version in `Cargo.toml` and `Cargo.lock`, then tag that
  commit on `main` as `vX.Y.Z` and push the tag. The `Release` workflow checks the tag against
  `Cargo.toml`, runs CI, and publishes a GitHub release with binaries.
- **Dependencies:** each Monday the `Dependency release` workflow takes Dependabot's PR of minor and
  patch updates, bumps the minor version in it, runs CI, then merges and releases it. If CI fails,
  the PR stays open. Major updates and GitHub Actions updates wait for a maintainer.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
