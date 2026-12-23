# Directory trust gate verification

`trust.qnt` models the gate of `cruise trust`: a launch that would read AI-tool
settings must start only when the directory it really runs in is one the user
approved (or below one, or a back-linked worktree of one). Directories are
identified by path and filesystem identity, a symlink or `..` leaving a trusted
tree is resolved first, and a damaged record trusts nothing. `invSafety` defines
legitimacy independently of the gate's own helpers.

```sh
bash scripts/check_trust_specs.sh
```

The script typechecks the model, runs its tests and 20,000 random samples, and
runs `quint verify` (Apalache) for 6 steps. It also requires a violation with
`--step stepWithWriter`: another process writing between the check and the
launch is a known gap, and the model must keep showing it. It then runs the
Rust record and resolution tests, the end-to-end gate tests with the built
binary and daemon and marker stubs for `claude`, jcode and devin
(`tests/trust_gate.rs`), and the spawn-site enumeration
(`tests/trust_spawn_sites.rs`), which fails when a child-process launch is added
without being listed as gated or exempt.

These bounded checks do not prove the Rust code. They do not cover files missing
from the settings list, backends starting to read more files, or changes made by
another process of the same user. Re-measure which repository files jcode and
devin execute whenever their version is raised.
