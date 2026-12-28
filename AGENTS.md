Use a fresh temporary CONFLUX_HOME. Never touch live accounts or copy tokens. Real providers require a fresh login with developer approval.
Even with CONFLUX_HOME, avoid real on/off, join, leave, wait and service commands. Test with temporary ClientPaths. Stop only PIDs you started.
Keep builds in this worktree's target/. Use fictional machine and user details.
Open PRs only on request. Release through the Release workflow, never by hand.
Run `git config core.hooksPath .githooks` once per clone.
Prove every fix in the PR. Keep a new test only if existing checks miss the bug and it would hurt normal users or risk tokens, access, spending, hub moves, updates, tool settings or provider traffic. "Tests kept: none" is fine.
Extend an existing test first. Wait for events with `common::eventually`, not sleeps.
