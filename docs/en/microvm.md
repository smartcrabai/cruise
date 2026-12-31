# MicroVM isolation (experimental)

MicroVM isolation is an experimental, unfinished feature behind the `microvm-experimental` build feature. Released builds do not include it, and it cannot run on AWS yet.

## Network rules

Programs in the isolated environment reach the network only through a proxy on the host. By default it allows reading from a fixed list of source hosts and package registries, and refuses everything else with HTTP 403 and an `x-deny-reason` header. A name that cannot be resolved gets HTTP 502.

Each task has a request budget of 10,000,000 bytes. A request is charged before its name is looked up, so a lookup that fails still counts.

## Go: `go_checksum_db`

The default rules allow only module downloads from `proxy.golang.org` for well-known module prefixes. They refuse the Go checksum database routes that Go needs to verify a new module, so a module that is missing from `go.sum` fails to download with:

```text
cruise: the default microVM egress rules do not let Go verify against the Go checksum database, so go.sum must already list every module that is downloaded. Run `go mod tidy` outside the microVM and commit go.sum.
```

Run `go mod tidy` outside the isolated environment, commit `go.sum`, and run the task again.
