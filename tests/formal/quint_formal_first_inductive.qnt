// Unbounded check for quint_formal_first: a person may renew fix rounds for ever, so a
// depth limit cannot cover every run. From ANY state satisfying `inductive`, one step
// must keep it; `init` satisfies it too. See QUINT_FORMAL_FIRST.md for the commands.
module quint_formal_first_inductive {
  import quint_formal_first.* from "./quint_formal_first"
  var stepped: bool

  pure val reviewing = Set("Draft Quint model", "Check Quint and render PNG", "Await model decision",
    "Preview blocked", "Decision suspended")
  val legacy = finished.union(Set("Resolve run flags", "Existing main workflow"))
  val states = legacy.union(reviewing).union(recovering).union(Set("Model approved", "Rejected: stop"))

  // Facts about reachable states that the safety properties rely on.
  val shape = all {
    states.contains(diagram.state),
    s.formal or legacy.contains(diagram.state),
    s.epoch >= 0, 0 <= s.lastApproved, s.lastApproved <= s.revision, s.list >= 0,
    s.list > 0 implies (s.formal and s.lastApproved > 0),
    s.list == 0 implies (s.rounds == 0 and s.unattended == 0 and s.input == 0 and s.reason == ""),
    Set("Mismatches listed", "Fix implementation", "Fix interrupted").union(paused).contains(diagram.state)
      implies s.list > 0,
    reviewing.contains(diagram.state) implies s.approved == 0,
    reviewing.exclude(Set("Draft Quint model")).contains(diagram.state) implies s.revision > 0,
    diagram.state == "Model approved" implies
      (s.approved > 0 and s.approved == s.revision and s.approved == s.lastApproved and s.shown == s.revision),
    (s.list > 0 and reviewing.union(Set("Model approved")).contains(diagram.state)) implies s.reason != "",
    diagram.state == "Rejected: stop" implies s.list == 0,
    (s.list == 0 and reviewing.union(Set("Model approved", "Existing main workflow")).contains(diagram.state))
      implies s.code == 0,
    diagram.state == "Resolve run flags" implies
      (s.revision == 0 and s.shown == 0 and s.approved == 0 and s.epoch == 0 and s.code == 0 and s.list == 0),
    (s.formal and maintaining.union(Set("Verify Quint against final behavior", "Final verification blocked"))
      .contains(diagram.state))
      implies s.code > 0,
  }
  val inductive = invSafety and shape

  action firstState = all { init, stepped' = false }
  action anyState = {
    nondet state = states.oneOf()
    nondet formal = Bool.oneOf()
    nondet canPublish = Bool.oneOf()
    nondet published = Bool.oneOf()
    nondet revision = Int.oneOf()
    nondet shown = Int.oneOf()
    nondet approved = Int.oneOf()
    nondet epoch = Int.oneOf()
    nondet lastApproved = Int.oneOf()
    nondet verified = Int.oneOf()
    nondet code = Int.oneOf()
    nondet list = Int.oneOf()
    nondet input = Int.oneOf()
    nondet rounds = Int.oneOf()
    nondet unattended = Int.oneOf()
    nondet reason = Set("", "AI judged the model wrong", "a person asked").oneOf()
    nondet evidence = evidenceKinds.powerset().oneOf()
    nondet prEvidence = evidenceKinds.powerset().oneOf()
    nondet maintenanceRecorded = Bool.oneOf()
    nondet maintenanceReport = Bool.oneOf()
    nondet maintenanceCached = Bool.oneOf()
    nondet prMaintenanceReport = Bool.oneOf()
    all {
      stepped' = false,
      diagram' = { state: state, via: "any" },
      s' = { formal: formal, canPublish: canPublish, revision: revision, shown: shown,
        approved: approved, epoch: epoch, evidence: evidence, prEvidence: prEvidence,
        lastApproved: lastApproved, verified: verified, code: code, list: list, input: input,
        rounds: rounds, unattended: unattended, reason: reason, published: published,
        maintenanceRecorded: maintenanceRecorded, maintenanceReport: maintenanceReport,
        maintenanceCached: maintenanceCached, prMaintenanceReport: prMaintenanceReport }
    }
  }
  action oneStep = all { inductive, step, stepped' = true }
  val preserved = stepped implies inductive
}
