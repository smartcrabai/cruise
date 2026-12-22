# Proposal: redo a task whose child session is gone

Status: design only. Production still refuses this retry. The model is `manager_child_read.qnt`; the diagram to approve is `manager_lost_child.png` (Japanese, source `manager_lost_child.dot`).

## Proposed behavior

`cruise manager retry GOAL TASK` on a Goal blocked for a child saves a new attempt of that task if the child session is gone, no process runs it, and its result cannot already be in the Goal branch. It starts nothing itself. The coordinator then starts the attempt in a new worktree and branch from the current Goal tip. Every refusal changes nothing and names the reason and the next command.

| Situation | Result |
| --- | --- |
| The session can be read | Refused; use `resume GOAL` |
| Damaged file, denied access, or the whole session storage is away | Refused; repair it, then `resume GOAL` |
| A process still runs the child | Refused; wait for it to end |
| It cannot be established whether a process runs it | Refused until the owner confirms that none does (choice 2) |
| Unknown task, integrated task, or task already being redone | Refused |
| Integration began and its outcome was not saved | Refused; review by hand (choice 4) |
| The Goal is blocked for a reason other than a child | Refused |
| Two children are gone | One retry each, in either order. The Goal stays blocked for the other one, and nothing starts until both are settled |
| The Goal is paused | Accepted; the Goal stays paused |

## What is kept

The retry deletes, moves, and commits nothing. The old worktree with its uncommitted changes, the old branch with its unintegrated commits, any files left in the session directory, and the old attempt record all stay. The command prints where they are, says so if one of them is already missing, and saves the places in the Goal. Automatic cleanup works from saved sessions, so it never reaches them; only a person removes them. If the old session comes back later, its result is neither integrated nor run again.

## Choices for the owner

1. **What counts as gone?** Recommendation: the session directory or `state.json` is still missing after the usual five reads, while the session storage itself can be listed. A missing file alone does not prove deletion: the read behind #971 failed while the child was running. The process check and keeping everything make a wrong guess harmless.
2. **What if the process cannot be identified?** The process is recorded only in the session that is gone. Recommendation: also save its PID and start time in the Goal at every launch. For attempts launched before that, refuse unless the owner adds an explicit confirmation such as `--not-running`. A wrong confirmation costs a duplicate run in a separate worktree, never a mixed result.
3. **What if the lost child had already finished?** Its commit may be complete but not integrated. Recommendation: redo the task and print that commit, because the evidence that it was finished properly is gone. Integrating it instead could be a separate, explicitly approved command.
4. **What if integration was interrupted as well?** Recommendation: keep refusing. It takes a daemon crash during integration and a lost session together, and guessing could apply a task twice. This case still has no command that continues the Goal.
5. **One retry per lost task, or all at once?** Recommendation: one each. The owner sees what is kept for every task, and the blocked Goal names the next one.
6. **Retry while the Goal is paused?** Recommendation: accept and stay paused. Otherwise neither `resume` nor `retry` can leave a pause over this block.
7. **Should the old worktree and branch ever be removed automatically?** Recommendation: no, not even when the Goal completes.

## Production changes this needs

Relaxing the check in `retry_task` alone would leave the Goal stuck. Found by reading the code at 79f828c; none of it was run:

- `count_active_children` and `validate_resume_capacity` read the session of every attempt of every Goal, so the old attempt would block the next dispatch again and also stop other Goals. Gone sessions of superseded and integrated attempts must not count. The model covers this within one Goal only.
- A Goal blocked because it could not account for another Goal's lost child must be able to `resume` once that child was given up.
- `select_retry_attempt` refuses while any reservation is pending, and `reserve_and_claim` refuses two of them. Both prevent recovery from two lost children.
- `pause` reports an error for every attempt whose session cannot be read, although the pause is saved. It should skip attempts that were given up. For the same reason it cannot signal a running child whose session is gone.
- `reconcile_applied` blocks with a `Manager startup requires review` reason that `resume GOAL` does not recognize. The model lets choice 4 continue once the session returns; production does not yet.

## Verification

`safety` contains the well-formedness of a state, and Apalache checks one transition from every well-formed state with two tasks and at most two attempts each. Because each transition preserves it, the result holds for traces of any length in this model, not only up to a bound. It is not a proof of the Rust code, the filesystem, or Git. Commands and agents that a dead process left behind, capacity, and several Goals are not modeled.
