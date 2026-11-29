# CVB Roadmap

## 0.8.2

**Next up:** Shell lifecycle and working-directory synchronization — return the invoking parent Bash shell to CVB's last working directory when CVB exits.

### Shell lifecycle and working-directory synchronization
- When a CVB session exits, return the invoking parent Bash shell to the last working directory used inside CVB.
- Report directory changes from the CVB shell to the parent wrapper, including the final directory immediately before an explicit `exit`.
- Handle deleted or otherwise inaccessible starting directories without leaving the parent shell stranded.
- Preserve paths containing spaces and unusual characters; clean up the temporary handoff state on every exit path.
- Add regression coverage for multiple directory changes, explicit exit after `cd`, and deletion of the original working directory while CVB is running.

### Long-running command completion notifications
- Treat a command block as notification-worthy only when its total execution time exceeds 30 seconds.
- Play the completion sound only if that CVB terminal is not focused when the command block finishes. Never ding for short commands or while the user is already looking at that terminal.
- Apply the threshold to the whole command block, including multi-line and compound command blocks, rather than individual lines.
- Investigate updating the terminal title to indicate that a long-running job has completed, without permanently overwriting the user's existing title or interfering with applications that manage it.
- Define sensible behavior for failures, compound command blocks, and focus changes immediately around completion.

### Intermittent pasted-code-block capture failure
- Investigate intermittent cases where CVB does not reliably accept a pasted code block or subsequently capture its command output into the clipboard.
- Trace the complete path from bracketed paste/input handling through shell prompt and continuation markers, command-block accounting, transcript capture, and clipboard dispatch.
- Reproduce the failure reliably and add regression tests before changing behavior.
- Verify multiline commands, compound commands, heredocs, rapid pastes, and output arriving across multiple PTY reads.

