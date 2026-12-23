// Directory trust gate.
//
// Only AI-tool settings are gated. jcode / devin / claude read them from disk
// by themselves, after Cruise checked, so check and launch are separate steps.
// Trust is per directory, given once; content changes do not ask again.
// A directory is identified by its resolved path AND its filesystem identity
// (inode + birth time): another directory moved onto a trusted path is not trusted.
module trust {
  type Loc = Apps | Repo | Other | Worktree
  type Spelling = Direct(Loc) | AliasInApps   // a symlink or `..` under Apps that lands in Other
  type Entry = Plan | Run | Exec | ManagerChild | HttpApi | Ci
  type Status = Idle | Checked | Refused | Started
  type Record = (Loc, int)

  pure val ENTRIES = Set(Plan, Run, Exec, ManagerChild, HttpApi, Ci)
  pure val LOCS = Set(Apps, Repo, Other, Worktree)
  pure val SPELLINGS = LOCS.map(l => Direct(l)).union(Set(AliasInApps))
  pure val IDS = Set(0, 1)

  var ident: Loc -> int        // which directory currently sits at each path
  var hasAi: Loc -> bool       // it contains an AI-tool settings file
  var wtMain: Loc              // main checkout the worktree claims in its .git file
  var backlinked: bool         // that main checkout lists the worktree back
  var records: Set[Record]     // trust file contents
  var recordOk: bool           // readable, owned by the user, 0600
  var status: Status
  var target: Loc              // directory the gate resolved for the pending launch
  var actual: Loc              // directory the program really starts in
  var pinned: bool             // CI one-shot --trust-workspace
  var consent: Set[Record]     // ghost: what the user had approved when the gate ran
  var launches: Set[bool]      // ghost: was each started launch actually allowed
  var raced: bool              // files changed between check and launch
  var diagram: { state: str, via: str }

  pure def resolve(s: Spelling): Loc = match s { | Direct(l) => l | AliasInApps => Other }

  // Repo is a child of Apps. Cruise's worktrees get no trust from path ancestors.
  pure def ancestry(l: Loc): Set[Loc] = if (l == Repo) Set(Repo, Apps) else Set(l)

  pure def covers(rs: Set[Record], id: Loc -> int, l: Loc): bool =
    ancestry(l).exists(a => rs.contains((a, id.get(a))))

  // A linked worktree also inherits the trust of its main checkout.
  pure def trusted(rs: Set[Record], id: Loc -> int, main: Loc, back: bool, l: Loc): bool =
    covers(rs, id, l) or (l == Worktree and back and covers(rs, id, main))

  // Ground truth, written independently of the gate on purpose: a launch at `l`
  // is legitimate only when the directory really standing at `l` is one the user
  // approved (or below one, or a genuine worktree of one). Mutating the gate's
  // `covers` / `trusted` / `resolve` must desynchronize the two.
  pure def truthCovers(rs: Set[Record], id: Loc -> int, l: Loc): bool =
    ancestry(l).exists(a => rs.exists(r => r._1 == a and r._2 == id.get(a)))

  pure def truthTrusted(rs: Set[Record], id: Loc -> int, main: Loc, back: bool, l: Loc): bool =
    truthCovers(rs, id, l) or (l == Worktree and back and truthCovers(rs, id, main))

  def allows(l: Loc, ciFlag: bool): bool =
    not(hasAi.get(l)) or ciFlag or (recordOk and trusted(records, ident, wtMain, backlinked, l))

  action init = all {
    ident' = LOCS.mapBy(_ => 0), hasAi' = LOCS.mapBy(l => l != Apps),
    wtMain' = Repo, backlinked' = true, records' = Set(), recordOk' = true,
    status' = Idle, target' = Repo, actual' = Repo, pinned' = false, consent' = Set(),
    launches' = Set(), raced' = false,
    diagram' = { state: "idle", via: "start" },
  }

  action keepDisk = all { ident' = ident, hasAi' = hasAi, wtMain' = wtMain, backlinked' = backlinked }
  action keepRecord = all { records' = records, recordOk' = recordOk }
  action keepRun = all { status' = status, target' = target, actual' = actual, pinned' = pinned, consent' = consent, launches' = launches }

  // `cruise trust <path>`: records the directory that is there now.
  action approve(l: Loc): bool = all {
    recordOk, records' = records.union(Set((l, ident.get(l)))), recordOk' = recordOk,
    keepDisk, keepRun, raced' = raced,
    diagram' = { state: "directory trusted", via: "user runs cruise trust" },
  }

  action untrust(l: Loc): bool = all {
    records' = records.filter(r => r._1 != l), recordOk' = recordOk,
    keepDisk, keepRun, raced' = raced,
    diagram' = { state: "trust removed", via: "user runs cruise trust --untrust" },
  }

  action corrupt: bool = all {
    recordOk' = false, records' = records,
    keepDisk, keepRun, raced' = raced,
    diagram' = { state: "record unreadable", via: "record damaged" },
  }

  // Content changes: pull, branch or fork checkout, agent writes.
  action change(l: Loc, ai: bool): bool = all {
    hasAi' = hasAi.set(l, ai), ident' = ident, wtMain' = wtMain, backlinked' = backlinked,
    raced' = (raced or (status == Checked and ai != hasAi.get(l))),
    keepRecord, keepRun,
    diagram' = { state: if (status == Checked) "checked, files changed" else "files changed", via: "content changes" },
  }

  // Move / rename / delete-and-recreate: a different directory at the same path.
  action replace(l: Loc, id: int): bool = all {
    ident' = ident.set(l, id), hasAi' = hasAi, wtMain' = wtMain, backlinked' = backlinked,
    raced' = (raced or (status == Checked and id != ident.get(l))),
    keepRecord, keepRun,
    diagram' = { state: "directory replaced", via: "move or rename" },
  }

  action setWorktree(m: Loc, back: bool): bool = all {
    status != Checked,
    wtMain' = m, backlinked' = back, ident' = ident, hasAi' = hasAi, raced' = raced,
    keepRecord, keepRun,
    diagram' = { state: "worktree pointer set", via: "worktree created or forged" },
  }

  action check(e: Entry, s: Spelling, ciFlag: bool): bool = all {
    status != Checked,
    ciFlag implies e == Ci,    // --trust-workspace is what CI passes
    val l = resolve(s)
    val real = match s { | Direct(d) => d | AliasInApps => Other } all {
      target' = l, actual' = real, pinned' = ciFlag, consent' = records,
      status' = if (allows(l, ciFlag)) Checked else Refused,
      diagram' = {
        state: if (allows(l, ciFlag)) "checked" else "blocked: nothing started",
        via: "session or step wants to start",
      },
    },
    raced' = false, keepDisk, keepRecord, launches' = launches,
  }

  // The backend reads the directory again here, on its own.
  action launch: bool = all {
    status == Checked,
    launches' = launches.union(Set(
      not(hasAi.get(actual)) or pinned or truthTrusted(consent, ident, wtMain, backlinked, actual)
    )),
    status' = Started, target' = target, actual' = actual, pinned' = pinned, consent' = consent,
    keepDisk, keepRecord, raced' = raced,
    diagram' = { state: "program started", via: "spawn" },
  }

  action userStep = any {
    nondet l = LOCS.oneOf() approve(l),
    nondet l = LOCS.oneOf() untrust(l),
    corrupt,
    launch,
    nondet e = ENTRIES.oneOf()
    nondet s = SPELLINGS.oneOf()
    nondet f = Set(true, false).oneOf()
    check(e, s, f),
  }

  action fileStep = any {
    nondet l = LOCS.oneOf() nondet ai = Set(true, false).oneOf() change(l, ai),
    nondet l = LOCS.oneOf() nondet id = IDS.oneOf() replace(l, id),
    nondet m = Set(Repo, Other).oneOf() nondet b = Set(true, false).oneOf() setWorktree(m, b),
  }

  // Files may change at any time, except while a launch is in flight.
  action step = any { userStep, all { status != Checked, fileStep } }

  // Same, but a concurrent writer acts inside the check-to-launch gap.
  action stepWithWriter = any { userStep, fileStep }

  // Untrusted AI settings never start a program.
  val invSafety = launches.forall(ok => ok)
  // The name the shared Apalache driver checks.
  val safety = invSafety

  run untrustedIsBlockedTest =
    init.then(check(Plan, Direct(Repo), false))
      .expect(status == Refused and launches == Set())

  run parentTrustCoversChildTest =
    init.then(approve(Apps)).then(check(Run, Direct(Repo), false)).then(launch)
      .expect(invSafety and launches.size() == 1)

  run changedContentDoesNotAskAgainTest =
    init.then(approve(Repo)).then(change(Repo, false)).then(change(Repo, true))
      .then(check(Exec, Direct(Repo), false))
      .expect(status == Checked)

  run aliasOutOfTrustedTreeIsBlockedTest =
    init.then(approve(Apps)).then(check(Run, AliasInApps, false))
      .expect(status == Refused)

  run replacedDirectoryIsBlockedTest =
    init.then(approve(Repo)).then(replace(Repo, 1)).then(check(Run, Direct(Repo), false))
      .expect(status == Refused)

  run worktreeInheritsTest =
    init.then(approve(Repo)).then(check(ManagerChild, Direct(Worktree), false)).then(launch)
      .expect(invSafety)

  run forgedWorktreeIsBlockedTest =
    init.then(approve(Repo)).then(setWorktree(Repo, false))
      .then(check(Run, Direct(Worktree), false))
      .expect(status == Refused)

  run untrustTest =
    init.then(approve(Repo)).then(untrust(Repo)).then(check(HttpApi, Direct(Repo), false))
      .expect(status == Refused)

  run damagedRecordTest =
    init.then(approve(Repo)).then(corrupt).then(check(HttpApi, Direct(Repo), false))
      .expect(status == Refused)

  run noAiSettingsNeedsNoTrustTest =
    init.then(change(Other, false)).then(check(Run, Direct(Other), false)).then(launch)
      .expect(invSafety)

  run ciFlagIsExplicitTest =
    init.then(check(Ci, Direct(Other), true)).then(launch).expect(invSafety)

  // Residual gap, kept visible on purpose: untrusted, no AI file at check time.
  run lateFileRaceTest =
    init.then(change(Other, false)).then(check(Run, Direct(Other), false))
      .then(change(Other, true)).then(launch)
      .expect(not(invSafety) and raced)
}
