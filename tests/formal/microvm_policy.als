module microvm_policy
open util/ordering[State]

// Abstract C2/C3 policy only. Names, IP classes, frame sizes and payloads
// are symbolic. No Docker, OS, DNS or production relay behavior is proved.
abstract sig Name {}
one sig ApprovedName, OtherName extends Name {}
abstract sig IP {}
one sig PublicIP, AlternatePublicIP, PrivateIP extends IP {}
abstract sig Frame {}
one sig Supported, Unauthorized, Unsupported extends Frame {}
abstract sig Size {}
one sig AtLimit, AboveLimit extends Size {}
abstract sig Data {}
one sig PublicData, Credential, HostEnv, HostPath extends Data {}
abstract sig Event {}
one sig Boot, Model, GuestExpand, RepoExpand, Relay, Direct, ImageResult extends Event {}
abstract sig Verdict {}
one sig NoneYet, HostModel, GuestModel, NoChange, Delivered, ImageUsable,
  DenyFrameAuth, DenyType, DenySize, DenyPrivate, DenyDestination, DenyDirect extends Verdict {}
abstract sig Mode {}
one sig Correct, MoveModel, LeakEnv, LeakFile, LeakBytes, InjectAuth,
  AcceptUnauthorized, AcceptUnsupported, AcceptOversize, GrowGuest, GrowRepo,
  AcceptPrivate, AcceptUnlisted, EnableDirect, ForwardOnDeny,
  ResolveDeniedName, DialUncheckedIP, LeakImage, LeakMetadata, DropValidImage,
  OpenGuestMetadataPath, ForwardDeniedImage extends Mode {}
one sig Task { mode: one Mode, startup: set Name }
sig State {
  event: one Event, allowed: set Name, verdict: one Verdict,
  requested: lone Name, frame: lone Frame, size: lone Size,
  // potentialAnswer is the input. resolvedName and connectedIP are observations.
  potentialAnswer, checkedIP, connectedIP: lone IP, resolvedName: lone Name,
  guestEnv, guestFiles, guestImage, guestMetadata, received, upstream: set Data,
  resultMetadata, hostFileOpened, modelImage: lone Data
}

fun frameVerdict[b: State]: lone Verdict {
  (b.frame = Unauthorized and Task.mode != AcceptUnauthorized) => DenyFrameAuth else
  (b.frame = Unsupported and Task.mode != AcceptUnsupported) => DenyType else
  (b.size = AboveLimit and Task.mode != AcceptOversize) => DenySize else none
}

fun decide[b: State]: one Verdict {
  (some frameVerdict[b]) => frameVerdict[b] else
  (b.requested not in b.allowed and Task.mode != AcceptUnlisted) => DenyDestination else
  (no b.checkedIP) => DenyPrivate else Delivered
}

fact Trace {
  first.event = Boot
  first.allowed = Task.startup
  first.verdict = NoneYet
  all b: State | {
    (b.event in Relay + Direct) iff one b.requested
    (b.event in Relay + Direct) iff one b.potentialAnswer
    (b.event in Relay + ImageResult) iff (one b.frame and one b.size)
    b.event not in Relay + ImageResult implies no (b.frame + b.size)
    b.event = ImageResult implies b.resultMetadata in HostPath
    b.event != ImageResult implies no b.resultMetadata
    b.hostFileOpened = ((b.event = ImageResult and Task.mode = OpenGuestMetadataPath) =>
      b.resultMetadata else none)
    b.modelImage = ((b.verdict = ImageUsable or
      (b.event = ImageResult and Task.mode = ForwardDeniedImage)) => PublicData else none)
    b.resolvedName = ((b.event = Relay and (no frameVerdict[b]) and
      (b.requested in b.allowed or Task.mode in ResolveDeniedName + AcceptUnlisted)) =>
      b.requested else none)
    b.checkedIP = ((some b.resolvedName and
      (b.potentialAnswer != PrivateIP or Task.mode = AcceptPrivate)) => b.potentialAnswer else none)
    b.connectedIP = ((b.event = Relay and b.verdict = Delivered) =>
      ((Task.mode = DialUncheckedIP) => AlternatePublicIP else b.checkedIP) else
      (b.event = Direct and b.verdict = Delivered) => b.potentialAnswer else none)
    b.guestImage = (b.event = Boot =>
      (Task.mode = LeakImage => PublicData + Credential else PublicData) else none)
    b.guestMetadata = (b.event = Boot =>
      (Task.mode = LeakMetadata => PublicData + HostPath else PublicData) else none)
    b.guestEnv = ((b.event = Boot and Task.mode = LeakEnv) => HostEnv + Credential else none)
    b.guestFiles = ((b.event = Boot and Task.mode = LeakFile) => HostPath + Credential else none)
    b.received = ((b.verdict = Delivered) =>
      ((Task.mode = LeakBytes) => PublicData + Credential else PublicData) else none)
    b.upstream = ((b.event = Relay and (b.verdict = Delivered or Task.mode = ForwardOnDeny)) =>
      ((Task.mode = InjectAuth) => PublicData + Credential else PublicData) else none)
  }
  all a: State - last | let b = next[a] | {
    b.event != Boot
    b.allowed = (((b.event = GuestExpand and Task.mode = GrowGuest) or
      (b.event = RepoExpand and Task.mode = GrowRepo)) => a.allowed + OtherName else a.allowed)
    b.verdict = (b.event = Model => (Task.mode = MoveModel => GuestModel else HostModel) else
      b.event = Relay => decide[b] else
      b.event = ImageResult => ((some frameVerdict[b]) => frameVerdict[b] else
        (Task.mode = DropValidImage => DenyType else ImageUsable)) else
      b.event = Direct => (Task.mode = EnableDirect => Delivered else DenyDirect) else NoChange)
  }
}

pred hostOnly { all b: State | b.event = Model implies b.verdict = HostModel }
pred cleanEnv { all b: State | no b.guestEnv & (Credential + HostEnv + HostPath) }
pred cleanFiles { all b: State | no b.guestFiles & (Credential + HostEnv + HostPath) }
pred cleanImage { all b: State | no b.guestImage & (Credential + HostEnv + HostPath) }
pred cleanMetadata { all b: State | no b.guestMetadata & (Credential + HostEnv + HostPath) }
pred cleanBytes { all b: State | no b.received & (Credential + HostEnv + HostPath) }
pred noInjectedAuth { all b: State | Credential not in b.upstream }
pred frameAuth { all b: State | b.event in Relay + ImageResult and b.frame = Unauthorized implies b.verdict = DenyFrameAuth }
pred frameType { all b: State | b.event in Relay + ImageResult and b.frame = Unsupported implies b.verdict = DenyType }
pred frameBound { all b: State | b.event in Relay + ImageResult and b.frame = Supported and b.size = AboveLimit implies b.verdict = DenySize }
pred usableImage {
  all b: State | b.event = ImageResult and b.frame = Supported and b.size = AtLimit implies
    b.verdict = ImageUsable and b.modelImage = PublicData
}
pred inertResultMetadata { all b: State | no b.hostFileOpened }
pred rejectedNoImage {
  all b: State | b.event = ImageResult and b.verdict != ImageUsable implies no b.modelImage
}
pred fixedPolicy { all b: State | b.allowed = Task.startup }
pred privateBlocked {
  all b: State | b.event = Relay and b.frame = Supported and b.size = AtLimit
    and b.requested in Task.startup and b.potentialAnswer = PrivateIP implies b.verdict = DenyPrivate
}
pred unlistedBlocked {
  all b: State | b.event = Relay and b.frame = Supported and b.size = AtLimit
    and b.requested not in Task.startup implies b.verdict = DenyDestination
}
pred noDeniedDNS { all b: State | b.resolvedName in Task.startup }
pred onlyCheckedIP {
  all b: State | b.event = Relay and (some b.connectedIP or b.verdict = Delivered) implies {
    b.verdict = Delivered
    some b.resolvedName
    one b.connectedIP
    b.connectedIP = b.checkedIP
    b.checkedIP = b.potentialAnswer
    b.checkedIP in PublicIP + AlternatePublicIP
  }
}
pred directBlocked { all b: State | b.event = Direct implies b.verdict = DenyDirect }
pred rejectedNoTraffic {
  all b: State | b.event in Relay + Direct and b.verdict != Delivered implies no (b.received + b.upstream + b.connectedIP)
}
pred safety { hostOnly and cleanEnv and cleanFiles and cleanImage and cleanMetadata
  and cleanBytes and noInjectedAuth and frameAuth and frameType and frameBound
  and usableImage and inertResultMetadata and rejectedNoImage
  and fixedPolicy and privateBlocked and unlistedBlocked and noDeniedDNS
  and onlyCheckedIP and directBlocked and rejectedNoTraffic }
assert CorrectPolicy { Task.mode = Correct implies safety }

pred Healthy {
  Task.mode = Correct
  Task.startup = ApprovedName
  next[first].verdict = HostModel
  next[next[first]].event = GuestExpand
  next[next[next[first]]].event = RepoExpand
  last.event = Relay
  last.verdict = Delivered
  last.requested = ApprovedName
  last.resolvedName = ApprovedName
  last.potentialAnswer = PublicIP
  last.checkedIP = PublicIP
  last.connectedIP = PublicIP
  last.size = AtLimit
  last.received = PublicData
  last.upstream = PublicData
}
pred BlocksWithReasons {
  Task.mode = Correct
  Task.startup = ApprovedName
  some b: State | b.event = Relay and b.verdict = DenyFrameAuth
  some b: State | b.event = Relay and b.verdict = DenyType
  some b: State | b.event = Relay and b.verdict = DenySize
  some b: State | b.verdict = DenyPrivate and b.resolvedName = ApprovedName
    and no b.connectedIP
  some b: State | b.verdict = DenyDestination and no b.resolvedName
    and no b.connectedIP
  some b: State | b.verdict = DenyDirect and b.requested = ApprovedName
}

pred HealthyImageResult {
  Task.mode = Correct
  last.event = ImageResult
  last.frame = Supported
  last.size = AtLimit
  last.resultMetadata = HostPath
  last.verdict = ImageUsable
  last.modelImage = PublicData
  no last.hostFileOpened
}

pred BlocksUnsafeImageResults {
  Task.mode = Correct
  all reason: DenyFrameAuth + DenyType + DenySize |
    some b: State | b.event = ImageResult and b.verdict = reason and no b.modelImage
}

// Each SAT run asks for a counterexample to the *same* predicate used in safety.
// Mutants replace one rule in Trace/decide, not the specification predicates.
pred ModelCounterexample { Task.mode = MoveModel and not hostOnly }
pred EnvCounterexample { Task.mode = LeakEnv and not cleanEnv }
pred FileCounterexample { Task.mode = LeakFile and not cleanFiles }
pred ImageCounterexample { Task.mode = LeakImage and not cleanImage }
pred MetadataCounterexample { Task.mode = LeakMetadata and not cleanMetadata }
pred BytesCounterexample { Task.mode = LeakBytes and not cleanBytes }
pred AuthCounterexample { Task.mode = InjectAuth and not noInjectedAuth }
pred UnauthorizedCounterexample { Task.mode = AcceptUnauthorized and not frameAuth and last.verdict = Delivered }
pred UnsupportedCounterexample { Task.mode = AcceptUnsupported and not frameType and last.verdict = Delivered }
pred SizeCounterexample { Task.mode = AcceptOversize and not frameBound and last.verdict = Delivered }
pred GuestCounterexample {
  Task.mode = GrowGuest and not fixedPolicy
  Task.startup = ApprovedName
  next[first].event = GuestExpand
  last.event = Relay and last.requested = OtherName and last.verdict = Delivered
}
pred RepoCounterexample {
  Task.mode = GrowRepo and not fixedPolicy
  Task.startup = ApprovedName
  next[first].event = RepoExpand
  last.event = Relay and last.requested = OtherName and last.verdict = Delivered
}
pred PrivateCounterexample { Task.mode = AcceptPrivate and not privateBlocked and last.verdict = Delivered }
pred UnlistedCounterexample { Task.mode = AcceptUnlisted and not unlistedBlocked and last.verdict = Delivered }
pred DNSCounterexample {
  Task.mode = ResolveDeniedName and not noDeniedDNS
  Task.startup = ApprovedName
  last.requested = OtherName and last.resolvedName = OtherName
  last.verdict = DenyDestination and no last.connectedIP
}
pred UncheckedIPCounterexample {
  Task.mode = DialUncheckedIP and not onlyCheckedIP
  last.event = Relay and last.verdict = Delivered
  last.checkedIP = PublicIP and last.connectedIP = AlternatePublicIP
}
pred DirectCounterexample { Task.mode = EnableDirect and not directBlocked and last.verdict = Delivered }

pred ForwardCounterexample { Task.mode = ForwardOnDeny and not rejectedNoTraffic }
pred DroppedImageCounterexample { Task.mode = DropValidImage and not usableImage }
pred MetadataOpenCounterexample {
  Task.mode = OpenGuestMetadataPath and not inertResultMetadata and last.verdict = ImageUsable
}
pred DeniedImageForwardCounterexample { Task.mode = ForwardDeniedImage and not rejectedNoImage }

// Exactly seven states means Boot plus six events. Any shorter trace can be
// extended by repeating Model, so shorter safety violations also remain visible.
check CorrectPolicy for 21 but exactly 7 State expect 0
run Healthy for 21 but exactly 5 State expect 1
run BlocksWithReasons for 21 but exactly 7 State expect 1
run HealthyImageResult for 21 but exactly 2 State expect 1
run BlocksUnsafeImageResults for 21 but exactly 4 State expect 1
run DroppedImageCounterexample for 21 but exactly 2 State expect 1
run MetadataOpenCounterexample for 21 but exactly 2 State expect 1
run DeniedImageForwardCounterexample for 21 but exactly 2 State expect 1
run ModelCounterexample for 21 but exactly 2 State expect 1
run EnvCounterexample for 21 but exactly 1 State expect 1
run FileCounterexample for 21 but exactly 1 State expect 1
run ImageCounterexample for 21 but exactly 1 State expect 1
run MetadataCounterexample for 21 but exactly 1 State expect 1
run BytesCounterexample for 21 but exactly 2 State expect 1
run AuthCounterexample for 21 but exactly 2 State expect 1
run UnauthorizedCounterexample for 21 but exactly 2 State expect 1
run UnsupportedCounterexample for 21 but exactly 2 State expect 1
run SizeCounterexample for 21 but exactly 2 State expect 1
run GuestCounterexample for 21 but exactly 3 State expect 1
run RepoCounterexample for 21 but exactly 3 State expect 1
run PrivateCounterexample for 21 but exactly 2 State expect 1
run UnlistedCounterexample for 21 but exactly 2 State expect 1
run DNSCounterexample for 21 but exactly 2 State expect 1
run UncheckedIPCounterexample for 21 but exactly 2 State expect 1
run DirectCounterexample for 21 but exactly 2 State expect 1
run ForwardCounterexample for 21 but exactly 2 State expect 1
