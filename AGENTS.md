Use a fresh temporary CONFLUX_HOME. Never touch live accounts or copy tokens. Real providers require a fresh login with developer approval.
Even with CONFLUX_HOME, avoid real on/off, join, leave, wait and service commands. Test with temporary ClientPaths. Stop only PIDs you started.
Keep builds in this worktree's target/. Use fictional machine and user details.
Open PRs only on request. Release through the Release workflow, never by hand.
Prove every fix in the PR. The proof need not become a permanent test; "Tests kept: none" is fine.
Keep a new test only if it catches a realistic bug that the compiler, Clippy and existing tests miss, and we would drop work to fix that bug for normal users. Don't keep tests for wording, layout or rare edge cases with harmless results.
Extend an existing test first, at the lowest layer that fails without the fix.
