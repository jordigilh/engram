# Runtime Image (retired)

> **Historical note.** The stateless container gateway was built from
> `Dockerfile.engram` and published as `quay.io/jordigilh/engram:runtime-latest`.
> That Dockerfile, its publish workflow, and the Python gateway it wrapped were
> removed in #308. There is no supported runtime image build, pull, or deployment
> path in the current repository. Do not run the old image against a current
> registry format; the Python gateway and the adapters it expected are gone.

The current gateway is the native Rust binary `engram-mcp` on `:8898`. Install
it from a GitHub Release or build it from source:

- [`RELEASE-RUST-BINARIES.md`](RELEASE-RUST-BINARIES.md)
- [`INSTALL.md`](INSTALL.md#9-install-the-native-engram-binaries)
- [`INSTALL-linux.md`](INSTALL-linux.md#7-install-the-native-engram-binaries)

Use [`native-instances.toml.example`](native-instances.toml.example) for the
native registry. It configures Hindsight, zvec-grep, and the Rust Serena
supervisor directly; there is no container bridge, Python multiplex, or
CocoIndex shadow backend to configure.

## Historical record

The retired image proxied or aggregated MCP backends from a mounted
`instances.toml`. Its operational details — including running it under launchd
and reconnecting clients after a restart — are preserved in the dated findings
and audits under [`audits/`](audits/) and [`findings/`](findings/). They do not
apply to the Rust-native deployment.
