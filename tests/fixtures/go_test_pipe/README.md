# Captured Go pipe streams

These files are real producer output captured on Linux, not hand-authored events.
The regression tests consume the committed bytes; Cargo/CI does not need Go or
network access to replay them.

- `capture.sh` was run with official Go 1.27.3. It creates a disposable module
  with a passing test, parallel pair, skip, attributes, artifact, failing test,
  logging benchmark, no-test-files package and a deliberately broken package.
- `capture_legacy.sh` was run with official Go 1.24.6. Its normal JSON run covers
  the historical lifecycle events. A separate `-json -v=false` benchmark run
  captures `bench`: with chatty JSON enabled, `b.Log` prints immediately instead
  of producing the buffered `--- BENCH:` report.
- `capture_bench.sh` was run with official Go 1.27.4 on Windows arm64. It runs
  one benchmark set (plain, two sub-benchmarks, a skip, and one that prints to
  stdout) chatty and then quiet (`-v=false`), so both streams of the same run
  can be compared, plus a `-fuzz` run with `-bench` in a second package, a
  `-count 6` run, a benchmark printing its own `b.N`, and a `TestMain` print.
- The scripts retain timestamps, timings and temporary artifact paths exactly
  as emitted. Regeneration changes those values, not the expected summaries.

Run each script with the corresponding Go binary first on `PATH`:

```sh
bash tests/fixtures/go_test_pipe/capture.sh
bash tests/fixtures/go_test_pipe/capture_legacy.sh
bash tests/fixtures/go_test_pipe/capture_bench.sh
```

| File | Producer / purpose |
| --- | --- |
| `core.jsonl` | `go test -json` with parallel tests, skip, empty package and logging benchmark |
| `auxiliary.jsonl` | `go test -json -artifacts` with `t.Attr` and `t.ArtifactDir` |
| `failure.jsonl` | One passing and one failing test with an exact source diagnostic |
| `package_less.jsonl` | Compiled test binary through `go tool test2json -t`, without `-p` |
| `package_less_no_time.jsonl` | Same producer without `-t` or `-p` |
| `mixed_downloads.jsonl` | `go test -json ... 2>&1` with a fresh module cache |
| `build_only.jsonl` | `go build -json` for the broken package, not a test report |
| `legacy_core.jsonl` | Go 1.24.6 lifecycle/parallel/skip/benchmark capture |
| `legacy_bench.jsonl` | Go 1.24.6 non-chatty logging benchmark emitting `Action: bench` |
| `bench_chatty.jsonl` | Go 1.27.4 `go test -json -bench .`: sub-benchmarks, a skipped benchmark, one printing to stdout; one row too fast to measure |
| `bench_quiet.jsonl` | The same run with `-v=false`: rows split in two events, stdout between a row's halves |
| `bench_fuzz.jsonl` | Go 1.27.4 `-fuzz` with `-bench` in one package |
| `bench_count.jsonl` | Go 1.27.4 `-count=6 -benchtime=1x`, chatty: six samples, two byte-identical |
| `bench_print_n.jsonl` | Go 1.27.4 `-v=false -benchtime=100ms`: the benchmark prints its own `b.N` |
| `testmain_stdout.jsonl` | Go 1.27.4 plain `go test -json`: `TestMain` prints `Benchmarks: 3` |
| `build_failure.jsonl` | Captured by hand (below): `go test -json` for a package that does not compile |
| `cold_build_failure.jsonl` | Captured by hand (below): `go test -json ./... 2>&1` with a fresh module cache and a package that does not compile |
| `finding_module.jsonl` | Captured by hand (below): `go test -json ./... 2>&1` with `GOFLAGS=-mod=mod` resolving a missing requirement |
| `quoted.diff` | Not a producer stream (below): a unified diff quoting `failure.jsonl` |

The modern capture script downloads pinned `golang.org/x/text v0.21.0` and
`golang.org/x/sync v0.10.0` only into disposable capture caches, to obtain genuine
`go: downloading` lines. They are not RTK dependencies. All intentionally failing
producer commands have their exit status checked by the scripts.

The tests add a BOM to the captured core stream and cut its final object in half
without rewriting any event. Separate synthetic malformed/future records test
lossless residual handling. Unknown auxiliary records remain verbatim alongside
the summary; they must not disable reduction of known events. Whole-output
assertions for the core and legacy benchmark captures pin all six lifecycle
handling decisions (`start`, `output`, `skip`, `pause`, `cont`, `bench`).

This does not change the runner or claim a partial stream proves a complete run;
existing incomplete-stream summary semantics remain outside this fix (#4693).

## Build-failure and quoted-input captures

`build_failure.jsonl` was captured with official Go 1.27.3 on Linux using
`go test -json ./broken` (exit 1), in module `example.com/rtk-round2` with
`go 1.27` and `broken/b.go` containing exactly:

```go
package broken

func Fail() { var _ = missing }
```

Its complete summary and both package-less captures have whole-output assertions:
recognized lifecycle/frame/build records must not leak into a raw JSON suffix.

`quoted.diff` is a unified diff of `failure.jsonl` against a copy with the first
`"Elapsed":0` replaced by `"Elapsed":0.001`. It is not a producer stream: all
context, hunk headers and changed records must survive auto-detection verbatim,
as must the Markdown example in the CLI regression test.

`cold_build_failure.jsonl` and `finding_module.jsonl` were captured with official
Go 1.27.1 on Linux using `go test -json ./... 2>&1` with `GOTOOLCHAIN=local` and an
empty `GOMODCACHE`. Both modules have `dep/d_test.go`:

```go
package dep

import (
	"testing"

	"github.com/google/go-cmp/cmp"
)

func TestDiff(t *testing.T) {
	if d := cmp.Diff(1, 1); d != "" {
		t.Fatal(d)
	}
}
```

For `cold_build_failure.jsonl`, `go.mod` declares `example.com/rtk-pipe-cold`,
`go 1.27` and `require github.com/google/go-cmp v0.7.0` with its `go.sum`, and
the module also has the `broken/b.go` above plus `broken/b_test.go`:

```go
package broken

import "testing"

func TestNever(t *testing.T) {}
```

The in-package test (not `package broken_test`) gives the
`broken [….broken.test]` import path. For `finding_module.jsonl`, `go.mod` declares only
`example.com/rtk-pipe-finding` and `go 1.27`, and the run sets
`GOFLAGS=-mod=mod`, so the go command resolves the requirement first.

Auto-detection looks past the download line and the build records to the first
test event, and stops at any other go command output.
