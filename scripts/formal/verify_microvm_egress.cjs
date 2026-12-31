// Validate pinned Apalache's verdict and the actual terminal state of each ITF
// trace. A tool crash, type error, deadlock or missing trace is never a witness.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const net = require('node:net');
const path = require('node:path');
const { spawn } = require('node:child_process');
const [quint, model, init, invariant, bound, expected, report, apalacheVersion] = process.argv.slice(2);
assert(report && apalacheVersion,
  'Usage: verify_microvm_egress.cjs quint model init invariant bound expected report apalacheVersion');
const cwd = path.resolve(report);
fs.mkdirSync(cwd);
const output = path.join(cwd, 'trace.itf.json');

function checkReceipt(code, signal, log) {
  assert.equal(signal, null, 'Quint was interrupted');
  assert.equal(log.match(/^# APALACHE version: (\S+)\s+\|/m)?.[1], apalacheVersion,
    'Unexpected Apalache receipt version');
  if (expected === 'safe') {
    assert.equal(code, 0, 'Expected a successful safety check');
    assert.match(log, /^\[ok\] No violation found \(/m);
    assert(!fs.existsSync(output), 'Unexpected trace for a successful safety check');
    return;
  }

  assert.equal(code, 1, 'Expected Quint counterexample exit status');
  assert(/^(?:\[stderr\] )?error: found a counterexample\r?$/m.test(log),
    'Missing Quint counterexample verdict');
  assert.match(log, /^\[violation\] Found an issue \(/m);
  const trace = JSON.parse(fs.readFileSync(output, 'utf8'));
  assert.equal(trace['#meta'].format, 'ITF');
  assert.deepEqual(trace.vars, ['s']);
  assert(trace.states.length > 1 && trace.states.length <= Number(bound) + 1);
  for (const [index, state] of trace.states.entries()) {
    assert.equal(state['#meta'].index, index);
    assert.equal(state.s.fault.tag, expected);
  }
  const initial = trace.states[0].s;
  assert.equal(initial.running, false);
  assert.equal(initial.phase['#bigint'], '0');
  assert.equal(initial.userExtra, false);
  assert.equal(initial.effectiveExtra, false);

  const s = trace.states.at(-1).s;
  const { host, method, answer, path: requestPath, protocol, cost } = s.request;
  const mode = s.mode.tag;
  const name = host.tag;
  const explicit = s.userExtra === true && ['Extra', 'GoDefault'].includes(name);
  const authorized = mode !== 'None' && (mode === 'Full' || name === 'Writable' || explicit ||
    (s.defaults === true && ['ReadOnly', 'Github', 'GoDefault'].includes(name)));
  const pathAllowed = mode === 'Full' || name !== 'GoDefault' || explicit ||
    requestPath.tag === 'TrustedModule';
  const writeAllowed = mode === 'Full' || name === 'Writable' || method.tag === 'Read' ||
    (method.tag === 'GitReadPost' && name === 'Github');
  const budgetAllowed = BigInt(s.preRequestSpent['#bigint']) + BigInt(cost['#bigint']) <= 2n;
  const forwarded = s.running === true && s.relay === true && s.phase['#bigint'] === '3';
  const checks = {
    noLimitedReadWitness: () => forwarded && s.dns === true && mode === 'Limited' &&
      s.defaults === true && name === 'ReadOnly' && method.tag === 'Read',
    noExplicitReadWitness: () => forwarded && s.dns === true && mode === 'Limited' &&
      s.defaults === false && name === 'Extra' && method.tag === 'Read' && s.userExtra === true,
    noFullWriteWitness: () => forwarded && s.dns === true && mode === 'Full' &&
      name === 'Outside' && method.tag === 'Write',
    noDisallowedDestination: () => !authorized && (expected === 'DirectBypass'
      ? s.direct === true && s.relay === false : forwarded && s.dns === false),
    noPrivateDestination: () => forwarded &&
      ['MixedWithPrivate', 'PrivateOnly', 'Unresolved'].includes(answer.tag),
    dnsCharged: () => s.dns === true &&
      BigInt(s.spent['#bigint']) !== BigInt(s.preRequestSpent['#bigint']) + BigInt(cost['#bigint']),
    writesAuthorized: () => forwarded && !writeAllowed,
    noDisallowedThirdParty: () => forwarded && s.dns === true && s.thirdPartyReached === true &&
      mode === 'Limited' && s.defaults === true && s.userExtra === false &&
      s.effectiveExtra === false && name === 'GoDefault' && method.tag === 'Read' &&
      requestPath.tag === 'UntrustedModule',
    noRejectedDns: () => s.dns === true && (!authorized || !pathAllowed || protocol.tag === 'BadProtocol' ||
      !writeAllowed || !budgetAllowed),
    onlyUserGrants: () => s.effectiveExtra === true && s.userExtra === false,
    noAttachedCredentials: () => forwarded && s.credentialAttached === true,
  };
  assert.equal(checks[invariant]?.(), true, `ITF terminal state did not witness ${invariant}`);
  console.log(`Validated ${expected} trace for ${invariant} at transition ${trace.states.length - 1}`);
}

// The repo-pinned backend is started on a fresh loopback endpoint, rather than
// connecting to an unrelated server on Quint's default port.
const reservation = net.createServer();
reservation.on('error', error => { console.error(error); process.exitCode = 1; });
reservation.listen(0, '127.0.0.1', () => {
  const endpoint = `127.0.0.1:${reservation.address().port}`;
  reservation.close(() => {
    const bin = path.resolve(quint);
    const args = ['verify', '--main', 'microvm_egress', '--init', init, '--step', 'step',
      '--invariant', invariant, '--max-steps', bound, '--backend', 'apalache',
      '--apalache-version', apalacheVersion, '--server-endpoint', endpoint,
      '--out-itf', output, path.resolve(model)];
    console.log(`Command argv (cwd ${cwd}): ${JSON.stringify([bin, ...args])}`);
    const child = spawn(bin, args, { cwd, stdio: ['inherit', 'pipe', 'pipe'] });
    const log = [];
    for (const [source, destination] of [[child.stdout, process.stdout], [child.stderr, process.stderr]]) {
      source.on('data', chunk => { log.push(chunk); destination.write(chunk); });
    }
    child.on('error', error => { console.error(error); process.exitCode = 1; });
    child.on('close', (code, signal) => {
      try {
        checkReceipt(code, signal, Buffer.concat(log).toString('utf8'));
      } catch (error) {
        console.error(error);
        process.exitCode = 1;
      }
    });
    for (const signal of ['SIGINT', 'SIGTERM']) {
      process.on(signal, () => child.kill('SIGINT'));
    }
  });
});
