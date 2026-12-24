// Formal-first gate and recovery from final-verification mismatches. See
// QUINT_FORMAL_FIRST.md for the design, its limits and the plain-language diagram.
module quint_formal_first {
  type Diagram = { state: str, via: str }
  type State = {
    formal: bool, canPublish: bool, revision: int, shown: int, approved: int,
    epoch: int, evidence: Set[str], prEvidence: Set[str],
    // The picture a person saw when they last approved; only "approve" writes it.
    lastApproved: int,
    // Model the successful final check compared with; 0 until it succeeds.
    verified: int,
    // Version of the written code; 0 before implementation.
    code: int,
    // Newest saved mismatch list (final-agent.json) and the list the latest fix was
    // given. Lists are numbered from 1.
    list: int, input: int,
    // Fix rounds used from the current budget of maxRounds. Only a person renews it.
    rounds: int,
    // Independent count of fixes the AI started since a person last acted.
    unattended: int,
    // Who asked for the changed model under review, shown with that review.
    reason: str,
    published: bool,
    maintenanceRecorded: bool, maintenanceReport: bool, maintenanceCached: bool,
    prMaintenanceReport: bool
  }
  var diagram: Diagram
  var s: State

  pure val evidenceKinds = Set("command output", "saved value / before and after", "recording link")
  // Fix rounds the AI may use before a person must decide again.
  pure val maxRounds = 3

  action start(formal: bool, canPublish: bool): bool = all {
    diagram' = { state: "Resolve run flags", via: "start" },
    s' = {
      formal: formal, canPublish: canPublish, revision: 0, shown: 0, approved: 0,
      epoch: 0, evidence: Set(), prEvidence: Set(),
      lastApproved: 0, verified: 0, code: 0, list: 0, input: 0, rounds: 0, unattended: 0,
      reason: "", published: false,
      maintenanceRecorded: false, maintenanceReport: false, maintenanceCached: false,
      prMaintenanceReport: false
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
  action reviseModel(choice: str): bool = all {
    choice == "revise",
    go("Draft Quint model", "request revision", { ...s, shown: 0, unattended: 0 })
  }
  action rejectFirst(choice: str): bool = all {
    choice == "reject", s.list == 0, go("Rejected: stop", "reject", { ...s, shown: 0 })
  }
  // Rejecting a changed model keeps the code and returns to the model approved before.
  action rejectChange(choice: str): bool = all {
    choice == "reject", s.list > 0,
    go("Paused: changed model rejected", "reject change; keep code",
      { ...s, shown: 0, approved: s.lastApproved, reason: "", unattended: 0 })
  }
  // Approval is a human action, so it also renews the fix rounds.
  action approveModel(choice: str, revision: int): bool = all {
    choice == "approve",
    go("Model approved", "approve", { ...s, approved: revision, lastApproved: s.shown, rounds: 0, unattended: 0 })
  }
  action decide(choice: str, epoch: int, revision: int): bool = all {
    diagram.state == "Await model decision",
    epoch == s.epoch, revision == s.shown, revision == s.revision,
    any { reviseModel(choice), rejectFirst(choice), rejectChange(choice), approveModel(choice, revision) }
  }
  action answer(choice: str): bool = decide(choice, s.epoch, s.revision)
  action staleAnswer(epoch: int, revision: int): bool = all {
    diagram.state == "Await model decision", epoch != s.epoch or revision != s.revision,
    go("Await model decision", "ignore stale answer", s)
  }
  action beginImplementation = all {
    diagram.state == "Model approved", s.approved > 0, s.approved == s.revision, s.list == 0,
    go("Existing main workflow", "start approved work", s)
  }
  // A re-approved model goes straight back to the final check, not through main again.
  action verifyReapproved = all {
    diagram.state == "Model approved", s.approved > 0, s.approved == s.revision, s.list > 0,
    go("Resolve repository maintenance", "verify re-approved model", { ...s, reason: "" })
  }
  // The check itself could not finish (tool, report or workspace error): there is no
  // mismatch list, so the same check is retried and no fix round is used.
  action finalCheckFailed = all {
    diagram.state == "Verify Quint against final behavior",
    go("Final verification blocked", "check failed", s)
  }
  action retryFinalCheck = all {
    diagram.state == "Final verification blocked",
    go("Resolve repository maintenance", "retry approved model", s)
  }
  // The check finished and disagrees. The numbered list is saved before anything else.
  // With rounds left the AI continues by itself; otherwise the run pauses for a person.
  action mismatchFound = all {
    diagram.state == "Verify Quint against final behavior",
    if (s.rounds < maxRounds)
      go("Mismatches listed", "mismatch; save list", { ...s, list: s.list + 1 })
    else
      go("Paused: fix rounds used up", "mismatch after last round; save list", { ...s, list: s.list + 1 })
  }
  // Default, nobody asked: the approved model is assumed right and stays as it is.
  action aiFixesCode = all {
    diagram.state == "Mismatches listed", s.rounds < maxRounds,
    go("Fix implementation", "default: AI fixes code from list",
      { ...s, input: s.list, rounds: s.rounds + 1, unattended: s.unattended + 1 })
  }
  // Exception: the AI judges the model wrong. It may only draft a proposal; the normal
  // check, picture and human decision are the only way on.
  action aiProposesModel = all {
    diagram.state == "Mismatches listed", s.rounds < maxRounds,
    go("Draft Quint model", "AI judges model wrong; propose change",
      { ...s, input: s.list, rounds: s.rounds + 1, unattended: s.unattended + 1,
        shown: 0, approved: 0, reason: "AI judged the model wrong" })
  }
  // Human only, at any time after the first mismatch.
  // Repository maintenance is part of each final check.
  val maintaining = Set("Resolve repository maintenance", "Maintain covered repository models",
    "Await updated repository model decision", "Repository model in sync", "Repository model update approved",
    "Write repository maintenance report", "Write repository maintenance marker", "Repository maintenance blocked")
  val recovering = maintaining.union(Set("Mismatches listed", "Fix implementation", "Fix interrupted",
    "Verify Quint against final behavior", "Final verification blocked",
    "Paused: fix rounds used up", "Paused: changed model rejected"))
  action humanFixesModel = all {
    s.list > 0, recovering.contains(diagram.state),
    go("Draft Quint model", "person: fix the model",
      { ...s, input: s.list, unattended: 0, shown: 0, approved: 0, reason: "a person asked" })
  }
  // Human only: the sole way to more rounds without a changed model.
  action humanContinues = all {
    diagram.state == "Paused: fix rounds used up",
    go("Mismatches listed", "person: continue for 3 more rounds", { ...s, rounds: 0, unattended: 0 })
  }
  // Human only: keep the earlier approved model and fix the code, with the person's notes.
  action humanRequestsCodeFix = all {
    diagram.state == "Paused: changed model rejected",
    go("Fix implementation", "person: fix the code instead",
      { ...s, input: s.list, rounds: 1, unattended: 0 })
  }
  action implementationFixed = all {
    diagram.state == "Fix implementation",
    go("Resolve repository maintenance", "code fixed; same approved model", { ...s, code: s.code + 1 })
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
    go("Resolve repository maintenance", "implementation and review complete", { ...s, code: 1 })
  }
  // finish_review calls maintain before quint-final. The per-entry classification,
  // reruns, scratch break and repair bound are detailed in formal_drift.qnt.
  action noCoverageRecord = all {
    diagram.state == "Resolve repository maintenance",
    go("Verify Quint against final behavior", "no repository coverage record", s)
  }
  action cachedMaintenance = all {
    diagram.state == "Resolve repository maintenance", s.maintenanceCached,
    go("Verify Quint against final behavior", "maintenance fingerprint still matches", s)
  }
  action scanCoveredModels = all {
    diagram.state == "Resolve repository maintenance",
    go("Maintain covered repository models", "compare changed paths with coverage", { ...s, maintenanceRecorded: false })
  }
  action repositoryModelInSync = all {
    diagram.state == "Maintain covered repository models",
    go("Repository model in sync", "as-is checks pass; unchanged model and no effect", s)
  }
  action repositoryUpdateReady = all {
    diagram.state == "Maintain covered repository models",
    go("Await updated repository model decision", "updated checks pass; scratch break fails; PNG ready", s)
  }
  action approveRepositoryUpdate = all {
    diagram.state == "Await updated repository model decision",
    // The decision is on the shown PNG. Unlike initial review, maintain_one
    // does not reread the candidate after the prompt returns.
    go("Repository model update approved", "approve updated PNG", s)
  }
  action rejectRepositoryUpdate = all {
    diagram.state == "Await updated repository model decision",
    go("Repository maintenance blocked", "reject updated model; stop this run", s)
  }
  action recordRepositorySync = all {
    Set("Repository model in sync", "Repository model update approved").contains(diagram.state),
    go("Maintain covered repository models", "host moves entry sync to HEAD and accumulates outcome",
      { ...s, maintenanceRecorded: true })
  }
  action noCoveredModelsLeft = all {
    diagram.state == "Maintain covered repository models",
    if (s.maintenanceRecorded)
      go("Write repository maintenance report", "covered entries processed", s)
    else go("Write repository maintenance marker", "no covered paths changed", s)
  }
  action writeMaintenanceReport = all {
    diagram.state == "Write repository maintenance report",
    go("Write repository maintenance marker", "save in-sync and approved outcomes", { ...s, maintenanceReport: true })
  }
  action finishMaintenance = all {
    diagram.state == "Write repository maintenance marker",
    go("Verify Quint against final behavior", "save maintained workspace fingerprint", { ...s, maintenanceCached: true })
  }
  action maintenanceFailed = all {
    Set("Resolve repository maintenance", "Maintain covered repository models",
      "Await updated repository model decision", "Repository model in sync", "Repository model update approved",
      "Write repository maintenance report", "Write repository maintenance marker").contains(diagram.state),
    go("Repository maintenance blocked", "maintenance error or interruption", s)
  }
  action retryMaintenance = all {
    diagram.state == "Repository maintenance blocked",
    go("Resolve repository maintenance", "resume finalizing run", s)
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
    go("PR created", "existing publication", { ...s, published: true })
  }
  action publishFormal = all {
    diagram.state == "Main workflow complete", s.canPublish, s.formal,
    go("PR created", "include available evidence and maintenance report", {
      ...s, prEvidence: s.evidence, prMaintenanceReport: s.maintenanceReport, published: true
    })
  }
  // The two paused states wait here until a person acts; the others are final.
  action stop = all {
    Set("Rejected: stop", "Paused: fix rounds used up", "Paused: changed model rejected",
      "Done without PR", "PR created").contains(diagram.state),
    diagram' = diagram, s' = s
  }

  action step = any {
    beginFormal, beginLegacy, draft, checkedAndRendered, previewFailed, retryPreview, suspend, resume,
    finalCheckFailed, retryFinalCheck, verifyReapproved,
    mismatchFound, aiFixesCode, aiProposesModel, implementationFixed, fixInterrupted, resumeFix,
    humanFixesModel, humanContinues, humanRequestsCodeFix,
    requestChanged, answer("revise"), answer("reject"),
    // An approval may name any revision; only the one shown counts.
    { nondet revision = 0.to(s.revision).oneOf(); decide("approve", s.epoch, revision) },
    staleAnswer(s.epoch - 1, s.revision), beginImplementation, completeLegacy, completeFormal,
    noCoverageRecord, cachedMaintenance, scanCoveredModels, repositoryModelInSync, repositoryUpdateReady,
    approveRepositoryUpdate, rejectRepositoryUpdate, recordRepositorySync, noCoveredModelsLeft,
    writeMaintenanceReport, finishMaintenance, maintenanceFailed, retryMaintenance,
    // The final check may be handed any model: the approved one, a replaced one, or 0.
    {
      nondet model = 0.to(s.revision).oneOf()
      nondet evidence = evidenceKinds.powerset().oneOf()
      any { checkAgainst(model, evidence), refuseOtherModel(model) }
    },
    finishWithoutPr, publishLegacy, publishFormal, stop
  }

  val finished = Set("Main workflow complete", "Done without PR", "PR created")
  val paused = Set("Paused: fix rounds used up", "Paused: changed model rejected")
  val needsApproval = finished.union(recovering).union(Set("Existing main workflow"))

  // Work, checks, pauses and publication all rest on the model a person last approved.
  val invGate = (s.formal and needsApproval.contains(diagram.state)) implies
    (s.approved > 0 and s.approved == s.lastApproved and s.approved <= s.revision)
  val invPreview = diagram.state == "Await model decision" implies
    (s.formal and s.revision > 0 and s.shown == s.revision and s.epoch > 0 and s.approved == 0
      and (s.list > 0 iff s.reason != ""))
  val invRejected = diagram.state == "Rejected: stop" implies (s.approved == 0 and s.code == 0)
  val invOff = not(s.formal) implies (s.revision == 0 and s.shown == 0 and s.approved == 0 and s.epoch == 0
    and s.lastApproved == 0 and s.verified == 0 and s.code == 0 and s.list == 0 and s.rounds == 0)
  val invEvidence = all {
    s.evidence.subseteq(evidenceKinds),
    if (diagram.state == "PR created" and s.formal) s.prEvidence == s.evidence else s.prEvidence == Set(),
    diagram.state == "PR created" implies s.canPublish
  }
  // The verified model is always the last one a human approved, and nothing formal
  // finishes without it.
  val invVerified = if (s.formal and finished.contains(diagram.state))
    (s.verified > 0 and s.verified == s.lastApproved)
    else s.verified == 0
  // The AI never starts more than maxRounds fixes without a human action: renewing
  // `rounds` anywhere else would leave it below the independent `unattended` count.
  val invRounds = all {
    0 <= s.unattended, s.unattended <= s.rounds, s.rounds <= maxRounds,
    diagram.state == "Paused: fix rounds used up" implies s.rounds == maxRounds,
    // Never a silent dead end: with no round left the run must be in the paused state.
    diagram.state == "Mismatches listed" implies s.rounds < maxRounds,
  }
  // Every fix works from the newest list.
  val invInput = all {
    0 <= s.input, s.input <= s.list,
    (s.list > 0 and not(Set("Mismatches listed", "Paused: fix rounds used up").contains(diagram.state)))
      implies s.input == s.list,
  }
  // Only "PR created" is published; every stop, pause or block publishes nothing.
  val invStops = all {
    s.published iff diagram.state == "PR created",
    not(finished.contains(diagram.state)) implies (s.evidence == Set() and s.prEvidence == Set()),
  }
  // Written code is never thrown away once a check has found mismatches.
  val invCodeKept = all { s.code >= 0, (s.list > 0 or paused.contains(diagram.state)) implies s.code > 0 }
  val invSafety = invGate and invPreview and invRejected and invOff and invEvidence
    and invVerified and invRounds and invInput and invStops and invCodeKept

  action toDecision = start(true, true).then(beginFormal).then(draft).then(checkedAndRendered)
  action toMaintenance = toDecision.then(answer("approve")).then(beginImplementation).then(completeFormal)
  action toFormalPublication = toMaintenance.then(noCoverageRecord)
  action toRepositoryDecision = toMaintenance.then(scanCoveredModels).then(repositoryUpdateReady)

  run formalWithEvidenceTest = toFormalPublication.then(checkAndRecord(evidenceKinds)).then(publishFormal)
    .expect(diagram.state == "PR created" and s.prEvidence == evidenceKinds and invSafety)
  run formalWithoutEvidenceTest = toFormalPublication.then(checkAndRecord(Set())).then(publishFormal)
    .expect(diagram.state == "PR created" and s.prEvidence == Set() and invSafety)
  run offPublishesNormallyTest = start(false, true).then(beginLegacy).then(completeLegacy).then(publishLegacy)
    .expect(diagram.state == "PR created" and s.revision == 0 and invSafety)
  run execNeverPublishesTest = start(true, false).then(beginFormal).then(draft).then(checkedAndRendered)
    .then(answer("approve")).then(beginImplementation).then(completeFormal).then(noCoverageRecord)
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
    .then(retryFinalCheck).then(noCoverageRecord).then(checkAndRecord(Set("command output"))).then(publishFormal)
    .expect(diagram.state == "PR created" and s.prEvidence == Set("command output") and invSafety)
  run editedAfterApprovalInvalidatesTest = toDecision.then(answer("approve")).then(requestChanged)
    .then(draft).then(checkedAndRendered)
    .expect(diagram.state == "Await model decision" and s.shown == 2 and s.approved == 0 and invSafety)
  run editedDuringReviewInvalidatesTest = toDecision.then(requestChanged).then(draft).then(checkedAndRendered)
    .expect(diagram.state == "Await model decision" and s.shown == 2 and s.approved == 0 and invSafety)

  action toMismatch = toFormalPublication.then(mismatchFound)
  action codeRound = aiFixesCode.then(implementationFixed).then(noCoverageRecord)
  action toReview = draft.then(checkedAndRendered)
  action approveChange = answer("approve").then(verifyReapproved).then(noCoverageRecord)
  action toRoundsUsedUp = toMismatch.then(codeRound).then(mismatchFound).then(codeRound)
    .then(mismatchFound).then(codeRound).then(mismatchFound)
  action toRejectedChange = toMismatch.then(aiProposesModel).then(toReview).then(answer("reject"))

  // Default path: nobody acts between the mismatch and publication.
  run aiFixesCodeAndPublishesTest = toMismatch.then(aiFixesCode)
    .expect(s.input == 1 and s.approved == 1 and s.unattended == 1 and invSafety)
    .then(implementationFixed).then(noCoverageRecord).then(checkAndRecord(Set("command output"))).then(publishFormal)
    .expect(diagram.state == "PR created" and s.verified == 1 and s.code == 2 and s.unattended == 1 and invSafety)
  run aiProposalNeedsApprovalTest = toMismatch.then(aiProposesModel).then(toReview)
    .expect(diagram.state == "Await model decision" and s.reason == "AI judged the model wrong"
      and s.approved == 0 and s.lastApproved == 1 and invSafety)
    .then(approveChange).then(checkAndRecord(Set())).then(publishFormal)
    .expect(diagram.state == "PR created" and s.verified == 2 and s.lastApproved == 2 and invSafety)
  run aiProposalCannotSkipApprovalTest = toMismatch.then(aiProposesModel).then(toReview)
    .then(any { verifyReapproved, checkAgainst(2, Set()) }).fail()
  run oldAnswerCannotApproveChangedModelTest = toMismatch.then(aiProposesModel).then(toReview)
    .then(decide("approve", 1, 1)).fail()
  run changedModelCanBeRevisedTest = toMismatch.then(aiProposesModel).then(toReview)
    .then(answer("revise")).then(toReview).then(approveChange)
    .expect(s.approved == 3 and s.rounds == 0 and invSafety)
  run reapprovalDoesNotRestartMainTest = toMismatch.then(aiProposesModel).then(toReview)
    .then(answer("approve")).then(beginImplementation).fail()
  run personFixesModelDuringCodeFixTest = toMismatch.then(aiFixesCode).then(humanFixesModel).then(toReview)
    .expect(s.reason == "a person asked" and s.approved == 0 and s.code == 1 and invSafety)
    .then(approveChange).expect(s.approved == 2 and invSafety)
  run personCannotChangeModelBeforeMismatchTest = toFormalPublication.then(humanFixesModel).fail()

  run unseenModelIsRefusedTest = toMismatch.then(codeRound).then(refuseOtherModel(0))
    .expect(diagram.state == "Final verification blocked" and s.verified == 0 and invSafety)
    .then(retryFinalCheck).then(noCoverageRecord).then(checkAndRecord(Set())).expect(s.verified == 1 and invSafety)
  run unseenModelCannotVerifyTest = toMismatch.then(codeRound).then(checkAgainst(0, Set())).fail()
  run replacedModelCannotVerifyTest = toMismatch.then(aiProposesModel).then(toReview).then(approveChange)
    .then(checkAgainst(1, Set())).fail()
  run interruptedFixKeepsRoundTest = toMismatch.then(aiFixesCode).then(fixInterrupted).then(resumeFix)
    .expect(diagram.state == "Fix implementation" and s.rounds == 1 and s.input == 1 and invSafety)
  run failedCheckUsesNoRoundTest = toMismatch.then(codeRound).then(finalCheckFailed).then(retryFinalCheck)
    .expect(s.rounds == 1 and s.list == 1 and invSafety)

  run lastRoundCanSucceedTest = toMismatch.then(codeRound).then(mismatchFound).then(codeRound)
    .then(mismatchFound).then(codeRound).then(checkAndRecord(Set())).then(publishFormal)
    .expect(diagram.state == "PR created" and s.unattended == maxRounds and invSafety)
  run usedUpRoundsPauseAndKeepWorkTest = toRoundsUsedUp.then(stop)
    .expect(diagram.state == "Paused: fix rounds used up" and s.unattended == maxRounds
      and s.list == maxRounds + 1 and s.code == maxRounds + 1 and not(s.published) and invSafety)
  run aiCannotContinueAfterRoundsTest = toRoundsUsedUp
    .then(any { aiFixesCode, aiProposesModel, resumeFix, retryFinalCheck, checkAndRecord(Set()) }).fail()
  run usedUpRoundsCannotPublishTest = toRoundsUsedUp.then(any { finishWithoutPr, publishFormal }).fail()
  run personContinuesThreeMoreRoundsTest = toRoundsUsedUp.then(humanContinues)
    .expect(diagram.state == "Mismatches listed" and s.rounds == 0 and s.code == maxRounds + 1 and invSafety)
    .then(codeRound).then(mismatchFound).then(codeRound).then(mismatchFound).then(codeRound).then(mismatchFound)
    .expect(diagram.state == "Paused: fix rounds used up" and s.code == 2 * maxRounds + 1 and invSafety)
  run personFixesModelAfterRoundsTest = toRoundsUsedUp.then(humanFixesModel).then(toReview)
    .expect(s.input == maxRounds + 1 and s.approved == 0 and s.rounds == maxRounds and invSafety)
    .then(approveChange).then(mismatchFound).then(codeRound).then(checkAndRecord(Set())).then(publishFormal)
    .expect(diagram.state == "PR created" and s.verified == 2 and s.rounds == 1 and invSafety)

  run rejectedChangeKeepsCodeTest = toMismatch.then(codeRound).then(mismatchFound).then(aiProposesModel)
    .then(toReview).then(answer("reject")).then(stop)
    .expect(diagram.state == "Paused: changed model rejected" and s.code == 2 and s.approved == 1
      and not(s.published) and invSafety)
  run rejectedChangeThenCodeFixTest = toRejectedChange.then(humanRequestsCodeFix)
    .then(implementationFixed).then(noCoverageRecord).then(checkAndRecord(Set())).then(publishFormal)
    .expect(diagram.state == "PR created" and s.verified == 1 and s.revision == 2 and s.code == 2 and invSafety)
  run rejectedModelCannotVerifyTest = toRejectedChange.then(humanRequestsCodeFix)
    .then(implementationFixed).then(noCoverageRecord).then(checkAgainst(2, Set())).fail()
  run rejectedChangeThenNewModelTest = toRejectedChange.then(humanFixesModel).then(toReview).then(approveChange)
    .expect(s.approved == 3 and s.code == 1 and invSafety)
  run rejectedChangeWaitsForPersonTest = toRejectedChange
    .then(any { aiFixesCode, aiProposesModel, resumeFix, retryFinalCheck, checkAndRecord(Set()),
      finishWithoutPr, publishFormal }).fail()

  run noCoveredChangesTest = toMaintenance.then(scanCoveredModels).then(noCoveredModelsLeft).then(finishMaintenance)
    .then(checkAndRecord(Set())).then(publishFormal)
    .expect(s.maintenanceCached and not(s.prMaintenanceReport) and invSafety)
  run repositoryModelsMaintainedBeforeFinalTest = toMaintenance.then(scanCoveredModels)
    .then(repositoryModelInSync).then(recordRepositorySync).then(repositoryUpdateReady)
    .then(approveRepositoryUpdate).then(recordRepositorySync).then(noCoveredModelsLeft)
    .then(writeMaintenanceReport).then(finishMaintenance).then(checkAndRecord(Set())).then(publishFormal)
    .expect(s.prMaintenanceReport and s.prEvidence == Set() and s.approved == 1 and invSafety)
  run updatedRepositoryModelNeedsApprovalBeforeSyncTest = toRepositoryDecision.then(recordRepositorySync).fail()
  run updatedRepositoryModelNeedsApprovalBeforeFinalCheckTest = toRepositoryDecision.then(checkAndRecord(Set())).fail()
  run rejectedRepositoryUpdateBlocksFinalCheckTest = toRepositoryDecision.then(rejectRepositoryUpdate)
    .expect(s.approved == 1 and not(s.maintenanceRecorded) and not(s.maintenanceReport) and invSafety)
    .then(checkAndRecord(Set())).fail()
  run interruptedRepositoryReviewStartsAgainTest = toRepositoryDecision.then(maintenanceFailed)
    .then(retryMaintenance).then(scanCoveredModels).then(repositoryUpdateReady)
    .expect(diagram.state == "Await updated repository model decision" and not(s.maintenanceRecorded) and invSafety)
  run retryCanReuseMaintainedWorkspaceTest = toMaintenance.then(scanCoveredModels)
    .then(repositoryModelInSync).then(recordRepositorySync).then(noCoveredModelsLeft)
    .then(writeMaintenanceReport).then(finishMaintenance).then(finalCheckFailed)
    .then(retryFinalCheck).then(cachedMaintenance).then(checkAndRecord(Set())).then(publishFormal)
    .expect(s.prMaintenanceReport and invSafety)
  run codeFixMaintainsRepositoryModelsAgainTest = toMismatch.then(aiFixesCode).then(implementationFixed)
    .then(scanCoveredModels).then(repositoryUpdateReady).then(rejectRepositoryUpdate)
    .expect(s.rounds == 1 and s.list == 1 and s.code == 2 and not(s.published) and invSafety)
    .then(humanFixesModel).then(toReview).then(approveChange)
    .expect(diagram.state == "Verify Quint against final behavior" and s.approved == 2 and invSafety)

  // Replay against `quint_workflow::Run` (src/quint_workflow/recovery/replay.rs): the
  // formal path up to a verified run, weighted so that random traces spend their steps on
  // recovery. The two extra actions exist only in the implementation, where a person can
  // select a main workflow step again; the fix rounds must survive that.
  action mainStepFailed = all {
    diagram.state == "Existing main workflow", s.formal,
    go("Main workflow step failed", "step failed", s)
  }
  action rerunMain = all {
    Set("Main workflow step failed", "Main workflow complete").contains(diagram.state), s.formal,
    go("Existing main workflow", "person selects a main workflow step", { ...s, verified: 0, evidence: Set() })
  }

  // Whether the implementation may take an action now. A saved `Run` does not tell the
  // repository maintenance steps from the final check, or an interrupted fix from a running one.
  pure val guarded = Set("mismatchFound", "aiFixesCode", "aiProposesModel", "humanFixesModel",
    "humanContinues", "humanRequestsCodeFix", "implementationFixed", "useApproved")
  def permitted(name: str): bool =
    if (name == "mismatchFound") maintaining.union(Set("Verify Quint against final behavior",
      "Final verification blocked")).contains(diagram.state)
    else if (name == "humanFixesModel") s.list > 0 and recovering.contains(diagram.state)
    else if (name == "humanContinues") diagram.state == "Paused: fix rounds used up"
    else if (name == "humanRequestsCodeFix") diagram.state == "Paused: changed model rejected"
    else if (name == "implementationFixed") Set("Fix implementation", "Fix interrupted").contains(diagram.state)
    else if (name == "useApproved") Set("Model approved", "Main workflow step failed",
      "Main workflow complete").contains(diagram.state)
    else diagram.state == "Mismatches listed"
  action refused(name: str): bool = all { not(permitted(name)), diagram' = diagram, s' = s }

  action replayInit = start(true, true)
  action replayStep = {
    nondet dice = 1.to(8).oneOf()
    nondet choice = Set("approve", "revise", "reject").filter(c => c != "reject" or s.list > 0 or dice <= 2).oneOf()
    nondet attempt = guarded.filter(name => not(permitted(name))).oneOf()
    any {
      beginFormal, draft, checkedAndRendered, retryPreview, resume,
      answer(choice),
      beginImplementation, verifyReapproved, completeFormal, noCoverageRecord,
      retryMaintenance, retryFinalCheck, mismatchFound, aiFixesCode,
      implementationFixed, resumeFix, humanContinues, humanRequestsCodeFix, rerunMain,
      all { dice == 5, aiProposesModel },
      all { dice <= 2, any { previewFailed, suspend, requestChanged, mainStepFailed,
        maintenanceFailed, finalCheckFailed, fixInterrupted, humanFixesModel } },
      all { dice == 3, checkAndRecord(Set()) },
      all { dice == 4, refused(attempt) },
    }
  }
}
