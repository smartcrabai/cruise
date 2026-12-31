// Validate pinned Apalache's verdict and the actual terminal state of each ITF
// trace. A tool crash, type error, deadlock or missing trace is never a witness.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const net = require('node:net');
const path = require('node:path');
const { spawn } = require('node:child_process');
const [quint, model, init, invariant, bound, expected, report, apalacheVersion] = process.argv.slice(2);
assert(report && apalacheVersion,
  'Usage: verify_microvm_lifecycle.cjs quint model init invariant bound expected report apalacheVersion');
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
  assert.equal(initial.ledger.tag, 'Intent');
  assert.equal(initial.creatorUp, true);
  assert.equal(initial.reconcilerUp, false);
  assert.equal(int(initial.holder), 1n);
  assert.equal(int(initial.ours), 0n);
  assert.equal(int(initial.created), 0n);
  assert.equal(initial.proven, false);
  assert.equal(initial.vmTerminated, false);

  const s = trace.states.at(-1).s;
  const ledger = s.ledger.tag;
  const reason = s.reason.tag;
  const ours = int(s.ours);
  const created = int(s.created);
  const launches = int(s.launchCount);
  const starts = int(s.workloadStarts);
  const holder = int(s.holder);
  const now = int(s.now);
  const open = ['Intent', 'Launching', 'Accepted', 'Unknown', 'Verified', 'InputOk', 'Executing',
    'WorkflowDone', 'Collected', 'Terminating'];
  const isOpen = open.includes(ledger);
  // Mirrors `sweepable` in the model: an unproven record, and the SweepSkipsClosed
  // mutant stops the sweep at closed records.
  const sweepable = !s.proven && (isOpen || s.fault.tag !== 'SweepSkipsClosed');
  const deadline = 3n;
  const checks = {
    noSuccessWitness: () => ledger === 'Terminated',
    noRecoveredWitness: () => ledger === 'Failed' && reason === 'Recovered',
    noUnconfirmedWitness: () => ledger === 'ClosedUnconfirmed',
    noInterruptWitness: () => ledger === 'Interrupted',
    noFlaggedWitness: () => ledger === 'Failed' && s.unconfirmed === true && s.proven === true,
    noUnprovenCloseWitness: () => ledger === 'Failed' && s.proven === false,
    noUnreachableCloseWitness: () => ledger === 'Failed' && s.proven === false
      && s.wrong === true && ours > 0n,
    noSweepWitness: () => s.swept === true,
    noTakeoverWitness: () => ledger === 'Interrupted' && holder === 2n,
    noHuntBeforeConfirmWitness: () => s.hunted === true && s.vmTerminated !== true,
    noRetryAfterUnknown: () => launches >= 2n,
    atMostOneLiveVm: () => ours >= 2n,
    successNeedsTermination: () => ledger === 'Terminated' && (ours !== 0n || s.decoy === true
      || s.vmTerminated !== true || s.proven !== true),
    callAfterWrite: () => created > 0n && ledger === 'Intent',
    workloadStartedOnce: () => starts >= 2n,
    closedLiveVmSweepable: () => !isOpen && ours > 0n && !sweepable,
    unprovenClosesOnlyAtDeadline: () => !isOpen && s.proven === false && ledger !== 'Rejected'
      && now < deadline,
    unprovenCloseFlagsLiveVm: () => !isOpen && s.proven === false && ledger !== 'Rejected'
      && ledger !== 'ClosedUnconfirmed' && ours > 0n && s.unconfirmed !== true,
    hooksOnlyProven: () => s.hookedUnproven === true,
    // Mirrors `unprovenHuntEnabled`: the HuntGated mutant gates the hunt on the
    // recorded VM, so an open proof-less record with our VM has no enabled hunt.
    unprovenHuntEnabled: () => ledger === 'Terminating' && s.proven === false && ours > 0n
      && s.fault.tag === 'HuntGated' && s.vmTerminated !== true,
    unprovenCloseNoMatchedVm: () => !isOpen && s.proven === false && ours > 0n
      && s.matched === true,
    doneOnlyAfterStart: () => ['WorkflowDone', 'Collected', 'Terminated'].includes(ledger)
      && starts === 0n,
    exclusiveDriver: () => (s.reconciled === true && holder !== 2n)
      || (s.inflight.tag !== 'NoReply' && holder !== 1n),
  };
  assert.equal(checks[invariant]?.(), true, `ITF terminal state did not witness ${invariant}`);
  console.log(`Validated ${expected} trace for ${invariant} at transition ${trace.states.length - 1}`);
}

// Quint's ITF encodes integers as {"#bigint": "n"} or plain numbers.
function int(value) {
  return BigInt(typeof value === 'object' ? value['#bigint'] : value);
}

// The repo-pinned backend is started on a fresh loopback endpoint, rather than
// connecting to an unrelated server on Quint's default port.
const reservation = net.createServer();
reservation.on('error', error => { console.error(error); process.exitCode = 1; });
reservation.listen(0, '127.0.0.1', () => {
  const endpoint = `127.0.0.1:${reservation.address().port}`;
  reservation.close(() => {
    const bin = path.resolve(quint);
    const args = ['verify', '--main', 'microvm_lifecycle', '--init', init, '--step', 'step',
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
