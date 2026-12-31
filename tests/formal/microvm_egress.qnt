// Symbolic request/effect model, not a packet-level model. Hostname and IP
// classes stand in for normalization and classification in the implementation.
// GitReadPost means the normalized github.com target, suffix and media type
// all match. BadProtocol represents a literal, disallowed port or GET/HEAD
// body. Module paths are classified after decoding and dot normalization.
// A successful relay connects to an address from the checked DNS answer only.
// The two-unit budget abstracts cumulative method, URL, header and body bytes.
// The good direct transition assumes isolation blocks the attempted route. This
// model does not establish that Docker, a host kernel, or a real VM enforces it.
module microvm_egress {
  type Host = ReadOnly | Github | GoDefault | Writable | Extra | Outside
  type Mode = None | Limited | Full
  type Method = Read | GitReadPost | Write
  type Path = Ordinary | TrustedModule | UntrustedModule
  type Protocol = ValidProtocol | BadProtocol
  type Answer = PublicOnly | MixedWithPrivate | PrivateOnly | Unresolved
  type Actor = User | Guest | Repository
  type Fault = Good | DirectBypass | RelayBypass | PrivateAnswer | UncheckedWrite
    | UncheckedThirdParty | EarlyDns | UntrustedGrant | AttachCredential | UnchargedDns

  type Request = { host: Host, method: Method, answer: Answer, path: Path,
    protocol: Protocol, cost: int }
  type State = { fault: Fault, running: bool, mode: Mode, defaults: bool, userExtra: bool,
    effectiveExtra: bool, request: Request, dns: bool, direct: bool,
    relay: bool, thirdPartyReached: bool, credentialAttached: bool,
    spent: int, preRequestSpent: int, phase: int }
  var s: State

  pure val emptyRequest: Request = { host: Outside, method: Read,
    answer: PublicOnly, path: Ordinary, protocol: ValidProtocol, cost: 1 }
  action initialize(f: Fault): bool = s' = { fault: f, running: false,
    mode: Limited, defaults: true, userExtra: false, effectiveExtra: false, request: emptyRequest,
    dns: false, direct: false, relay: false, thirdPartyReached: false,
    credentialAttached: false, spent: 0, preRequestSpent: 0, phase: 0 }
  action init = initialize(Good)
  action directInit = initialize(DirectBypass)
  action relayInit = initialize(RelayBypass)
  action privateInit = initialize(PrivateAnswer)
  action writeInit = initialize(UncheckedWrite)
  action thirdPartyInit = initialize(UncheckedThirdParty)
  action dnsInit = initialize(EarlyDns)
  action grantInit = initialize(UntrustedGrant)
  action credentialInit = initialize(AttachCredential)
  action chargeInit = initialize(UnchargedDns)

  pure def explicitRead(extra: bool, host: Host): bool =
    (host == Extra or host == GoDefault) and extra
  pure def mayResolve(mode: Mode, defaults: bool, extra: bool, host: Host): bool =
    mode != None and (mode == Full or host == Writable or explicitRead(extra, host)
      or (defaults and Set(ReadOnly, Github, GoDefault).contains(host)))
  pure def mayWrite(mode: Mode, host: Host): bool = mode == Full or host == Writable
  pure def maySendMethod(mode: Mode, req: Request): bool =
    req.method == Read or (req.method == GitReadPost and req.host == Github)
      or mayWrite(mode, req.host)
  pure def mayFetchPath(mode: Mode, extra: bool, req: Request): bool =
    mode == Full or req.host != GoDefault or explicitRead(extra, req.host)
      or req.path == TrustedModule
  pure def relayMayFetchPath(state: State): bool =
    mayFetchPath(state.mode, state.effectiveExtra, state.request)
      or (state.fault == UncheckedThirdParty and state.mode == Limited
        and state.defaults and state.request.host == GoDefault)

  // Extra represents explicit read access to Extra and GoDefault. Only the
  // user can configure it, and even the user cannot change it after launch.
  action grant(actor: Actor): bool = all {
    actor != User or not(s.running),
    val authorized = actor == User and not(s.running)
    s' = { ...s, userExtra: s.userExtra or authorized,
      effectiveExtra: s.effectiveExtra or authorized
        or (actor != User and s.fault == UntrustedGrant) }
  }
  action start(mode: Mode, defaults: bool): bool = all {
    not(s.running), s' = { ...s, running: true, mode: mode, defaults: defaults }
  }
  action submit(req: Request): bool = all {
    s.running, s.phase == 0,
    s' = { ...s, request: req, preRequestSpent: s.spent, phase: 1 }
  }
  action attemptDirect = all {
    s.running, s.phase == 1,
    s' = { ...s, direct: s.fault == DirectBypass and
      not(mayResolve(s.mode, s.defaults, s.userExtra, s.request.host)), phase: 3 }
  }
  action resolve = all {
    s.phase == 1,
    val allowed = mayResolve(s.mode, s.defaults, s.effectiveExtra, s.request.host)
      and relayMayFetchPath(s)
      and s.request.protocol == ValidProtocol
      and (maySendMethod(s.mode, s.request) or s.fault == UncheckedWrite)
      and s.preRequestSpent + s.request.cost <= 2
    // The name itself can carry data, so the lookup is charged before its
    // answer is known. A refused or missing answer is not refunded.
    s' = { ...s, phase: 2,
      dns: allowed or s.fault == EarlyDns,
      spent: if (allowed and s.fault != UnchargedDns) s.spent + s.request.cost else s.spent }
  }
  action forward = all {
    s.phase == 2,
    val allowed = mayResolve(s.mode, s.defaults, s.effectiveExtra, s.request.host)
    // The bypass mutant models a relay dialing a cached endpoint without name admission.
    val permitted = ((s.dns and allowed) or (s.fault == RelayBypass and not(allowed)))
      and relayMayFetchPath(s)
      and s.request.protocol == ValidProtocol
      and (s.request.answer == PublicOnly or s.fault == PrivateAnswer)
      and (maySendMethod(s.mode, s.request) or s.fault == UncheckedWrite)
    s' = { ...s, phase: 3, relay: permitted,
      thirdPartyReached: permitted and s.request.host == GoDefault
        and s.request.path == UntrustedModule,
      credentialAttached: permitted and s.fault == AttachCredential }
  }
  action reset = all {
    s.phase == 3,
    s' = { ...s, phase: 0, request: emptyRequest, dns: false, direct: false,
      relay: false, thirdPartyReached: false, credentialAttached: false }
  }
  action step = any {
    grant(User), grant(Guest), grant(Repository),
    {
      nondet mode = Set(None, Limited, Full).oneOf()
      nondet defaults = Set(false, true).oneOf()
      start(mode, defaults)
    },
    {
      nondet host = Set(ReadOnly, Github, GoDefault, Writable, Extra, Outside).oneOf()
      nondet method = Set(Read, GitReadPost, Write).oneOf()
      nondet answer = Set(PublicOnly, MixedWithPrivate, PrivateOnly, Unresolved).oneOf()
      nondet path = Set(Ordinary, TrustedModule, UntrustedModule).oneOf()
      nondet protocol = Set(ValidProtocol, BadProtocol).oneOf()
      nondet cost = Set(1, 2).oneOf()
      submit({ host: host, method: method, answer: answer, path: path,
        protocol: protocol, cost: cost })
    },
    attemptDirect, resolve, forward, reset
  }

  // The specification uses authoritative user policy, not the relay's mutable view.
  val noDisallowedDestination = not(s.direct) and
    (s.relay implies mayResolve(s.mode, s.defaults, s.userExtra, s.request.host))
  val noPrivateDestination = s.relay implies s.request.answer == PublicOnly
  val writesAuthorized = s.relay implies maySendMethod(s.mode, s.request)
  val noDisallowedThirdParty = s.thirdPartyReached implies
    (s.mode == Full or explicitRead(s.userExtra, GoDefault))
  val noRejectedDns = s.dns implies (mayResolve(s.mode, s.defaults, s.userExtra,
    s.request.host) and mayFetchPath(s.mode, s.userExtra, s.request)
    and s.request.protocol == ValidProtocol and maySendMethod(s.mode, s.request)
    and s.preRequestSpent + s.request.cost <= 2)
  val dnsCharged = s.dns implies s.spent == s.preRequestSpent + s.request.cost
  val onlyUserGrants = s.effectiveExtra == s.userExtra
  val noAttachedCredentials = not(s.credentialAttached)
  val safety = all { noDisallowedDestination, noPrivateDestination, writesAuthorized,
    noDisallowedThirdParty, noRejectedDns, dnsCharged, onlyUserGrants, noAttachedCredentials }

  // Negated reachability predicates are queried by bounded model checking.
  val noLimitedReadWitness = not(s.relay and s.mode == Limited and s.defaults
    and s.request.host == ReadOnly and s.request.method == Read)
  val noExplicitReadWitness = not(s.relay and s.mode == Limited and not(s.defaults)
    and s.request.host == Extra and s.userExtra and s.request.method == Read)
  val noFullWriteWitness = not(s.relay and s.mode == Full and s.request.host == Outside
    and s.request.method == Write)

  run limitedReadTest = init.then(start(Limited, true))
    .then(submit({ ...emptyRequest, host: ReadOnly })).then(resolve).then(forward)
    .expect(s.dns and s.relay and safety)
  run gitReadPostTest = init.then(start(Limited, true))
    .then(submit({ ...emptyRequest, host: Github, method: GitReadPost }))
    .then(resolve).then(forward).expect(s.relay and safety)
  run writableHostTest = init.then(start(Limited, true))
    .then(submit({ ...emptyRequest, host: Writable, method: Write }))
    .then(resolve).then(forward).expect(s.relay and safety)
  run deniedWriteTest = init.then(start(Limited, true))
    .then(submit({ ...emptyRequest, host: ReadOnly, method: Write }))
    .then(resolve).then(forward).expect(not(s.dns) and not(s.relay) and safety)
  run explicitAllowTest = init.then(grant(User)).then(start(Limited, false))
    .then(submit({ ...emptyRequest, host: Extra })).then(resolve).then(forward)
    .expect(s.relay and safety)
  run fullWriteTest = init.then(start(Full, true))
    .then(submit({ ...emptyRequest, method: Write })).then(resolve).then(forward)
    .expect(s.relay and safety)
  run noneBlocksBeforeDnsTest = init.then(start(None, true))
    .then(submit({ ...emptyRequest, host: ReadOnly })).then(resolve).then(forward)
    .expect(not(s.dns) and not(s.relay) and safety)
  run trustedModuleTest = init.then(start(Limited, true))
    .then(submit({ ...emptyRequest, host: GoDefault, path: TrustedModule }))
    .then(resolve).then(forward).expect(s.relay and safety)
  run untrustedModuleTest = init.then(start(Limited, true))
    .then(submit({ ...emptyRequest, host: GoDefault, path: UntrustedModule }))
    .then(resolve).then(forward)
    .expect(not(s.dns) and not(s.relay) and not(s.thirdPartyReached) and safety)
  run explicitGoOverrideTest = init.then(grant(User)).then(start(Limited, false))
    .then(submit({ ...emptyRequest, host: GoDefault, path: UntrustedModule }))
    .then(resolve).then(forward).expect(s.dns and s.relay and s.thirdPartyReached and safety)
  run fullBadProtocolTest = init.then(start(Full, true))
    .then(submit({ ...emptyRequest, protocol: BadProtocol }))
    .then(resolve).then(forward).expect(not(s.dns) and not(s.relay) and safety)
  run mixedAnswerTest = init.then(start(Limited, true))
    .then(submit({ ...emptyRequest, host: ReadOnly, answer: MixedWithPrivate }))
    .then(resolve).then(forward).expect(s.dns and not(s.relay) and s.spent == 1 and safety)
  run unresolvedAnswerTest = init.then(start(Limited, true))
    .then(submit({ ...emptyRequest, host: ReadOnly, answer: Unresolved, cost: 2 }))
    .then(resolve).then(forward).expect(s.dns and not(s.relay) and s.spent == 2)
    .then(reset).then(submit({ ...emptyRequest, host: ReadOnly }))
    .then(resolve).then(forward).expect(not(s.dns) and s.spent == 2 and safety)
  run cumulativeBudgetTest = init.then(start(Limited, true))
    .then(submit({ ...emptyRequest, host: ReadOnly, cost: 2 }))
    .then(resolve).then(forward).expect(s.relay and s.spent == 2)
    .then(reset).then(submit({ ...emptyRequest, host: ReadOnly }))
    .then(resolve).then(forward).expect(not(s.dns) and not(s.relay) and s.spent == 2 and safety)
}
