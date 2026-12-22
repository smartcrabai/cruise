// Formal-first gate and recovery from final-verification mismatches. See
// QUINT_FORMAL_FIRST.md for the design, its limits and the plain-language diagram.
module quint_formal_first {
  type Diagram = { state: str, via: str }
  type State = {
    formal: bool, canPublish: bool, revision: int, shown: int, approved: int,
    epoch: int, evidence: Set[str], prEvidence: Set[str],
    // Written only by a human "approve"; never cleared, so a gate cannot forge it.
    lastApproved: int,
    // Model the successful final check compared with; 0 until it succeeds.
    verified: int,
    // Newest saved mismatch list (final-agent.json), the list the current fix was
    // given, and the fix rounds used. Lists are numbered from 1.
    list: int, input: int, rounds: int
  }
  var diagram: Diagram
  var s: State

  pure val evidenceKinds = Set("command output", "saved value / before and after", "recording link")
  // Fix rounds per execution, shared by implementation and model fixes.
  pure val maxRounds = 3

  action start(formal: bool, canPublish: bool): bool = all {
    diagram' = { state: "Resolve run flags", via: "start" },
    s' = {
      formal: formal, canPublish: canPublish, revision: 0, shown: 0, approved: 0,
      epoch: 0, evidence: Set(), prEvidence: Set(),
      lastApproved: 0, verified: 0, list: 0, input: 0, rounds: 0
    }
  }
  action init = {
    nondet formal = Set(false, true).oneOf()
    nondet canPublish = Set(false, true).oneOf()
    start(formal, canPublish)
  }
  action go(state: str, via: str, after: State): bool = all {
    diagram' = { state: state, via: via }, s' = after
  }

  action beginFormal = all {
    diagram.state == "Resolve run flags", s.formal,
    go("Draft Quint model", "formal_methods on", s)
  }
  action beginLegacy = all {
    diagram.state == "Resolve run flags", not(s.formal),
    go("Existing main workflow", "formal_methods off", s)
  }
  action draft = all {
    diagram.state == "Draft Quint model",
    go("Check Quint and render PNG", "new revision", { ...s, revision: s.revision + 1, shown: 0 })
  }
  action checkedAndRendered = all {
    diagram.state == "Check Quint and render PNG",
    go("Await model decision", "checks pass; PNG ready", { ...s, shown: s.revision, epoch: s.epoch + 1 })
  }
  action previewFailed = all {
    diagram.state == "Check Quint and render PNG",
    go("Preview blocked", "check or render failed", s)
  }
  action retryPreview = all {
    diagram.state == "Preview blocked",
    go("Check Quint and render PNG", "retry", s)
  }
  action suspend = all {
    diagram.state == "Await model decision",
    go("Decision suspended", "interrupt", { ...s, shown: 0 })
  }
  action resume = all {
    diagram.state == "Decision suspended",
    go("Check Quint and render PNG", "resume", s)
  }
  action requestChanged = all {
    Set("Await model decision", "Model approved", "Preview blocked").contains(diagram.state),
    go("Draft Quint model", "candidate changed", { ...s, shown: 0, approved: 0 })
  }
  action decide(choice: str, epoch: int, revision: int): bool = all {
    diagram.state == "Await model decision",
    epoch == s.epoch, revision == s.shown, revision == s.revision,
    any {
      all { choice == "revise", go("Draft Quint model", "request revision", { ...s, shown: 0 }) },
      all { choice == "reject", go("Rejected: stop", "reject", { ...s, shown: 0 }) },
      all { choice == "approve", go("Model approved", "approve",
        { ...s, approved: revision, lastApproved: revision }) }
    }
  }
  action answer(choice: str): bool = decide(choice, s.epoch, s.revision)
  action staleAnswer(epoch: int, revision: int): bool = all {
    diagram.state == "Await model decision", epoch != s.epoch or revision != s.revision,
    go("Await model decision", "ignore stale answer", s)
  }
  action beginImplementation = all {
    diagram.state == "Model approved", s.approved > 0, s.approved == s.revision, s.rounds == 0,
    go("Existing main workflow", "start approved work", s)
  }
  // A re-approved model goes straight back to the final check, not through main again.
  action verifyReapproved = all {
    diagram.state == "Model approved", s.approved > 0, s.approved == s.revision, s.rounds > 0,
    go("Verify Quint against final behavior", "verify re-approved model", s)
  }
  // The check itself could not finish (tool, report or workspace error): there is no
  // mismatch list, so the same check is retried and no fix round is used.
  action finalCheckFailed = all {
    diagram.state == "Verify Quint against final behavior",
    go("Final verification blocked", "check failed", s)
  }
  action retryFinalCheck = all {
    diagram.state == "Final verification blocked",
    go("Verify Quint against final behavior", "retry approved model", s)
  }
  // The check finished and disagrees. The numbered list is saved before anything else.
  action mismatchFound = all {
    diagram.state == "Verify Quint against final behavior",
    if (s.rounds < maxRounds)
      go("Mismatches listed", "mismatch; save list", { ...s, list: s.list + 1 })
    else
      go("Fix rounds used up: stop", "mismatch after last round; save list", { ...s, list: s.list + 1 })
  }
  // The implementation is wrong: the approved model is left exactly as it is.
  action fixImplementation = all {
    diagram.state == "Mismatches listed", s.rounds < maxRounds,
    go("Fix implementation", "code is wrong; pass list",
      { ...s, input: s.list, rounds: s.rounds + 1 })
  }
  // The model is wrong: approval is withdrawn before drafting, so only the normal
  // draft, check, picture and human decision can lead back to the final check.
  action fixModel = all {
    diagram.state == "Mismatches listed", s.rounds < maxRounds,
    go("Draft Quint model", "model is wrong; pass list, drop approval",
      { ...s, input: s.list, rounds: s.rounds + 1, shown: 0, approved: 0 })
  }
  action implementationFixed = all {
    diagram.state == "Fix implementation",
    go("Verify Quint against final behavior", "code fixed; same approved model", s)
  }
  action fixInterrupted = all {
    diagram.state == "Fix implementation",
    go("Fix interrupted", "interrupt or step failure", s)
  }
  action resumeFix = all {
    diagram.state == "Fix interrupted",
    go("Fix implementation", "resume same round and list", s)
  }
  action completeLegacy = all {
    diagram.state == "Existing main workflow", not(s.formal),
    go("Main workflow complete", "existing checks", s)
  }
  action completeFormal = all {
    diagram.state == "Existing main workflow", s.formal,
    go("Verify Quint against final behavior", "implementation and review complete", s)
  }
  // `model` is what the check actually compared with; 0 is one no human ever saw.
  action checkAgainst(model: int, evidence: Set[str]): bool = all {
    diagram.state == "Verify Quint against final behavior", evidence.subseteq(evidenceKinds),
    model == s.approved,
    go("Main workflow complete", "verified; retain observed evidence",
      { ...s, evidence: evidence, verified: model })
  }
  action checkAndRecord(evidence: Set[str]): bool = checkAgainst(s.approved, evidence)
  action refuseOtherModel(model: int): bool = all {
    diagram.state == "Verify Quint against final behavior", model != s.approved,
    go("Final verification blocked", "not the approved model; refuse", s)
  }
  action finishWithoutPr = all {
    diagram.state == "Main workflow complete", not(s.canPublish),
    go("Done without PR", "no eligible publication", s)
  }
  action publishLegacy = all {
    diagram.state == "Main workflow complete", s.canPublish, not(s.formal),
    go("PR created", "existing publication", s)
  }
  action publishFormal = all {
    diagram.state == "Main workflow complete", s.canPublish, s.formal,
    go("PR created", "include available evidence", { ...s, prEvidence: s.evidence })
  }
  action stop = all {
    Set("Rejected: stop", "Fix rounds used up: stop", "Done without PR", "PR created").contains(diagram.state),
    diagram' = diagram, s' = s
  }

  action step = any {
    beginFormal, beginLegacy, draft, checkedAndRendered, previewFailed, retryPreview, suspend, resume,
    finalCheckFailed, retryFinalCheck, verifyReapproved,
    mismatchFound, fixImplementation, fixModel, implementationFixed, fixInterrupted, resumeFix,
    requestChanged, answer("revise"), answer("reject"), answer("approve"),
    staleAnswer(s.epoch - 1, s.revision), beginImplementation, completeLegacy, completeFormal,
    // The final check may be handed any model: the approved one, a replaced one, or 0.
    {
      nondet model = 0.to(s.revision).oneOf()
      nondet evidence = evidenceKinds.powerset().oneOf()
      any { checkAgainst(model, evidence), refuseOtherModel(model) }
    },
    finishWithoutPr, publishLegacy, publishFormal, stop
  }

  val finished = Set("Main workflow complete", "Done without PR", "PR created")
  val needsApproval = finished.union(Set("Existing main workflow", "Verify Quint against final behavior",
    "Final verification blocked", "Mismatches listed", "Fix implementation", "Fix interrupted",
    "Fix rounds used up: stop"))

  val invGate = (s.formal and needsApproval.contains(diagram.state)) implies
    (s.revision > 0 and s.approved == s.revision and s.shown == s.revision
      and s.lastApproved == s.revision)
  val invPreview = diagram.state == "Await model decision" implies
    (s.formal and s.revision > 0 and s.shown == s.revision and s.epoch > 0 and s.approved == 0)
  val invRejected = diagram.state == "Rejected: stop" implies (s.approved == 0 and s.prEvidence == Set())
  val invOff = not(s.formal) implies (s.revision == 0 and s.shown == 0 and s.approved == 0 and s.epoch == 0
    and s.lastApproved == 0 and s.verified == 0 and s.list == 0 and s.rounds == 0)
  val invEvidence = all {
    s.evidence.subseteq(evidenceKinds),
    if (diagram.state == "PR created" and s.formal) s.prEvidence == s.evidence else s.prEvidence == Set(),
    diagram.state == "PR created" implies s.canPublish
  }
  // The verified model is always the last one a human approved, and nothing formal
  // finishes without it.
  val invVerified = if (s.formal and finished.contains(diagram.state))
    (s.verified > 0 and s.verified == s.lastApproved and s.verified == s.revision)
    else s.verified == 0
  // At most maxRounds fixes; every fix got the newest list; a new list needs a decision.
  val invRounds = all {
    s.rounds >= 0, s.rounds <= maxRounds, s.input == s.rounds,
    if (Set("Mismatches listed", "Fix rounds used up: stop").contains(diagram.state))
      s.list == s.rounds + 1
    else s.list == s.input,
    diagram.state == "Mismatches listed" implies s.rounds < maxRounds,
  }
  val invExhausted = diagram.state == "Fix rounds used up: stop" implies
    (s.rounds == maxRounds and s.verified == 0 and s.prEvidence == Set())
  val invSafety = invGate and invPreview and invRejected and invOff and invEvidence
    and invVerified and invRounds and invExhausted

  action toDecision = start(true, true).then(beginFormal).then(draft).then(checkedAndRendered)
  action toFormalPublication = toDecision.then(answer("approve")).then(beginImplementation).then(completeFormal)

  run formalWithEvidenceTest = toFormalPublication.then(checkAndRecord(evidenceKinds)).then(publishFormal)
    .expect(diagram.state == "PR created" and s.prEvidence == evidenceKinds and invSafety)
  run formalWithoutEvidenceTest = toFormalPublication.then(checkAndRecord(Set())).then(publishFormal)
    .expect(diagram.state == "PR created" and s.prEvidence == Set() and invSafety)
  run offPublishesNormallyTest = start(false, true).then(beginLegacy).then(completeLegacy).then(publishLegacy)
    .expect(diagram.state == "PR created" and s.revision == 0 and invSafety)
  run execNeverPublishesTest = start(true, false).then(beginFormal).then(draft).then(checkedAndRendered)
    .then(answer("approve")).then(beginImplementation).then(completeFormal)
    .then(checkAndRecord(Set("command output"))).then(finishWithoutPr)
    .expect(diagram.state == "Done without PR" and s.prEvidence == Set() and invSafety)
  run offExecNeverPublishesTest = start(false, false).then(beginLegacy).then(completeLegacy).then(finishWithoutPr)
    .expect(diagram.state == "Done without PR" and s.revision == 0 and invSafety)
  run rejectStopsTest = toDecision.then(answer("reject")).then(stop)
    .expect(diagram.state == "Rejected: stop" and invSafety)
  run revisionNeedsNewApprovalTest = toDecision.then(answer("revise")).then(draft).then(checkedAndRendered)
    .then(staleAnswer(1, 1)).expect(diagram.state == "Await model decision" and s.approved == 0 and invSafety)
    .then(decide("approve", 2, 2)).then(beginImplementation)
    .expect(diagram.state == "Existing main workflow" and s.approved == 2 and invSafety)
  run interruptionNeedsNewPromptTest = toDecision.then(suspend).then(resume).then(checkedAndRendered)
    .then(staleAnswer(1, 1)).expect(diagram.state == "Await model decision" and s.approved == 0 and invSafety)
    .then(decide("approve", 2, 1)).expect(s.approved == 1 and invSafety)
  run renderFailureBlocksApprovalTest = start(true, true).then(beginFormal).then(draft).then(previewFailed)
    .expect(diagram.state == "Preview blocked" and s.shown == 0 and s.epoch == 0 and invSafety)
    .then(retryPreview).then(checkedAndRendered).expect(diagram.state == "Await model decision" and invSafety)
  run failedDraftCanBeRepairedTest = start(true, true).then(beginFormal).then(draft).then(previewFailed)
    .then(requestChanged).then(draft).then(checkedAndRendered)
    .expect(diagram.state == "Await model decision" and s.shown == 2 and s.approved == 0 and invSafety)
  run finalVerificationFailureBlocksPrTest = toFormalPublication.then(finalCheckFailed)
    .expect(diagram.state == "Final verification blocked" and s.prEvidence == Set() and invSafety)
    .then(retryFinalCheck).then(checkAndRecord(Set("command output"))).then(publishFormal)
    .expect(diagram.state == "PR created" and s.prEvidence == Set("command output") and invSafety)
  run editedAfterApprovalInvalidatesTest = toDecision.then(answer("approve")).then(requestChanged)
    .then(draft).then(checkedAndRendered)
    .expect(diagram.state == "Await model decision" and s.shown == 2 and s.approved == 0 and invSafety)
  run editedDuringReviewInvalidatesTest = toDecision.then(requestChanged).then(draft).then(checkedAndRendered)
    .expect(diagram.state == "Await model decision" and s.shown == 2 and s.approved == 0 and invSafety)

  action toMismatch = toFormalPublication.then(mismatchFound)
  action codeRound = fixImplementation.then(implementationFixed)
  action modelRound = fixModel.then(draft).then(checkedAndRendered).then(answer("approve")).then(verifyReapproved)

  run mismatchFixedInCodeTest = toMismatch.then(fixImplementation)
    .expect(s.input == 1 and s.approved == 1 and invSafety)
    .then(implementationFixed).then(checkAndRecord(Set("command output"))).then(publishFormal)
    .expect(diagram.state == "PR created" and s.verified == 1 and s.rounds == 1 and invSafety)
  run mismatchFixedInModelTest = toMismatch.then(fixModel)
    .expect(s.input == 1 and s.approved == 0 and invSafety)
    .then(draft).then(checkedAndRendered).then(answer("approve")).then(verifyReapproved)
    .then(checkAndRecord(Set())).then(publishFormal)
    .expect(diagram.state == "PR created" and s.verified == 2 and s.lastApproved == 2 and invSafety)
  run changedModelCannotSkipApprovalTest = toMismatch.then(fixModel).then(draft).then(checkedAndRendered)
    .expect(diagram.state == "Await model decision" and s.approved == 0 and s.lastApproved == 1 and invSafety)
    .then(verifyReapproved).fail()
  run oldAnswerCannotApproveChangedModelTest = toMismatch.then(fixModel).then(draft).then(checkedAndRendered)
    .then(decide("approve", 1, 1)).fail()
  run changedModelCanBeRevisedTest = toMismatch.then(fixModel).then(draft).then(checkedAndRendered)
    .then(answer("revise")).then(draft).then(checkedAndRendered).then(answer("approve")).then(verifyReapproved)
    .expect(s.approved == 3 and s.rounds == 1 and invSafety)
  run rejectedModelFixStopsTest = toMismatch.then(fixModel).then(draft).then(checkedAndRendered)
    .then(answer("reject")).then(stop).expect(diagram.state == "Rejected: stop" and invSafety)
  run reapprovalDoesNotRestartMainTest = toMismatch.then(fixModel).then(draft).then(checkedAndRendered)
    .then(answer("approve")).then(beginImplementation).fail()
  run unseenModelIsRefusedTest = toMismatch.then(codeRound).then(refuseOtherModel(0))
    .expect(diagram.state == "Final verification blocked" and s.verified == 0 and invSafety)
    .then(retryFinalCheck).then(checkAndRecord(Set())).expect(s.verified == 1 and invSafety)
  run unseenModelCannotVerifyTest = toMismatch.then(codeRound).then(checkAgainst(0, Set())).fail()
  run replacedModelCannotVerifyTest = toMismatch.then(modelRound).then(checkAgainst(1, Set())).fail()
  run interruptedFixKeepsRoundTest = toMismatch.then(fixImplementation).then(fixInterrupted).then(resumeFix)
    .expect(diagram.state == "Fix implementation" and s.rounds == 1 and s.input == 1 and invSafety)
  run failedCheckUsesNoRoundTest = toMismatch.then(codeRound).then(finalCheckFailed).then(retryFinalCheck)
    .expect(s.rounds == 1 and s.list == 1 and invSafety)
  run lastRoundCanSucceedTest = toMismatch.then(codeRound).then(mismatchFound).then(modelRound)
    .then(mismatchFound).then(codeRound).then(checkAndRecord(Set())).then(publishFormal)
    .expect(diagram.state == "PR created" and s.rounds == maxRounds and s.verified == 2 and invSafety)
  run exhaustedRoundsStopTest = toMismatch.then(codeRound).then(mismatchFound).then(modelRound)
    .then(mismatchFound).then(codeRound).then(mismatchFound).then(stop)
    .expect(diagram.state == "Fix rounds used up: stop" and s.rounds == maxRounds and s.list == maxRounds + 1 and invSafety)
  run exhaustedCannotFixAgainTest = toMismatch.then(codeRound).then(mismatchFound).then(codeRound)
    .then(mismatchFound).then(codeRound).then(mismatchFound).then(any { fixImplementation, fixModel }).fail()
  run exhaustedCannotFinishTest = toMismatch.then(codeRound).then(mismatchFound).then(codeRound)
    .then(mismatchFound).then(codeRound).then(mismatchFound)
    .then(any { checkAndRecord(Set()), retryFinalCheck, finishWithoutPr, publishFormal }).fail()
}
