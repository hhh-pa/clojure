package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/hhh-pa/clojure/scripts/ci/go/internal/cmdtest"
)

// Goldens were generated from the Python oracle
// (scripts/ci/h2h_compare.py, now removed) and diffed byte-for-byte
// at generation time:
//
//	python3 h2h_compare.py --label recipes \
//	  --jvm testdata/base-shard-0.json testdata/base-shard-1.json \
//	  --rs testdata/chal.json \
//	  --merged-jvm testdata/golden-merged-base.json \
//	  --merged-rs testdata/golden-merged-chal.json \
//	  --summary-file testdata/golden-summary-default.md \
//	  > testdata/golden-default.txt
//
// The ins/report-only goldens use the same fixtures with
// --metrics ins --margin 0.01 --base-name rs-to
// --challenger-name rs-from and --report-only respectively.

func TestGoldenDefault(t *testing.T) {
	bin := cmdtest.Build(t, ".")
	work := t.TempDir()
	summary := filepath.Join(work, "summary.md")
	mergedJVM := filepath.Join(work, "merged-jvm.json")
	mergedRS := filepath.Join(work, "merged-rs.json")
	stdout, stderr, code := cmdtest.RunBothEnv(t, bin, ".", nil,
		"--label", "recipes",
		"--jvm", "testdata/base-shard-0.json", "testdata/base-shard-1.json",
		"--rs", "testdata/chal.json",
		"--merged-jvm", mergedJVM, "--merged-rs", mergedRS,
		"--summary-file", summary)
	if stderr != "" {
		t.Fatalf("stderr:\n%s", stderr)
	}
	if code != 1 {
		t.Fatalf("exit = %d, want 1", code)
	}
	if stdout != cmdtest.Golden(t, "testdata/golden-default.txt") {
		t.Fatalf("stdout differs from golden:\n%s", diffText(cmdtest.Golden(t, "testdata/golden-default.txt"), stdout))
	}
	gotSummary, err := os.ReadFile(summary)
	if err != nil {
		t.Fatal(err)
	}
	if string(gotSummary) != cmdtest.Golden(t, "testdata/golden-summary-default.md") {
		t.Fatalf("summary differs from golden:\n%s", diffText(cmdtest.Golden(t, "testdata/golden-summary-default.md"), string(gotSummary)))
	}
	assertMergedEqual(t, "testdata/golden-merged-base.json", mergedJVM)
	assertMergedEqual(t, "testdata/golden-merged-chal.json", mergedRS)
}

func TestGoldenIns(t *testing.T) {
	bin := cmdtest.Build(t, ".")
	work := t.TempDir()
	summary := filepath.Join(work, "summary.md")
	stdout, code := cmdtest.Run(t, bin, ".",
		"--label", "recipes-rsrs",
		"--base-name", "rs-to", "--challenger-name", "rs-from",
		"--jvm", "testdata/base-shard-0.json", "testdata/base-shard-1.json",
		"--rs", "testdata/chal.json",
		"--metrics", "ins", "--margin", "0.01",
		"--summary-file", summary)
	if code != 1 {
		t.Fatalf("exit = %d, want 1", code)
	}
	if stdout != cmdtest.Golden(t, "testdata/golden-ins.txt") {
		t.Fatalf("stdout differs from golden:\n%s", diffText(cmdtest.Golden(t, "testdata/golden-ins.txt"), stdout))
	}
	gotSummary, err := os.ReadFile(summary)
	if err != nil {
		t.Fatal(err)
	}
	if string(gotSummary) != cmdtest.Golden(t, "testdata/golden-summary-ins.md") {
		t.Fatalf("summary differs from golden:\n%s", diffText(cmdtest.Golden(t, "testdata/golden-summary-ins.md"), string(gotSummary)))
	}
}

func TestGoldenReportOnly(t *testing.T) {
	bin := cmdtest.Build(t, ".")
	stdout, code := cmdtest.Run(t, bin, ".",
		"--label", "recipes",
		"--jvm", "testdata/base-shard-0.json", "testdata/base-shard-1.json",
		"--rs", "testdata/chal.json",
		"--report-only")
	if code != 0 {
		t.Fatalf("exit = %d, want 0", code)
	}
	if stdout != cmdtest.Golden(t, "testdata/golden-reportonly.txt") {
		t.Fatalf("stdout differs from golden:\n%s", diffText(cmdtest.Golden(t, "testdata/golden-reportonly.txt"), stdout))
	}
}

func TestUsageErrors(t *testing.T) {
	bin := cmdtest.Build(t, ".")
	for _, args := range [][]string{
		{},
		{"--label", "x"},
		{"--label", "x", "--jvm", "testdata/chal.json"},
		{"--label", "x", "--jvm", "testdata/chal.json", "--rs", "testdata/chal.json", "--bogus"},
		{"--label", "x", "--jvm", "testdata/chal.json", "--rs", "testdata/chal.json", "--margin", "abc"},
		{"--label", "x", "--jvm", "testdata/chal.json", "--rs", "testdata/chal.json", "--metrics", "cpu,bogus"},
		{"--label", "x", "--jvm", "testdata/does-not-exist.json", "--rs", "testdata/chal.json"},
		{"--label", "x", "--jvm", "testdata/chal.json", "--rs", "testdata/chal.json", "--allow-extra-challenger=true"},
	} {
		_, stderr, code := cmdtest.RunBothEnv(t, bin, ".", nil, args...)
		if code != 2 {
			t.Fatalf("%v: exit = %d, want 2", args, code)
		}
		if !strings.HasPrefix(stderr, "h2h_compare: ") {
			t.Fatalf("%v: stderr = %q, want h2h_compare prefix", args, stderr)
		}
	}
}

// assertMergedEqual compares merged leg JSONs semantically: Go sorts
// object keys where Python preserves insertion order, so only the
// parsed content must match.
func assertMergedEqual(t *testing.T, goldenPath, gotPath string) {
	t.Helper()
	decode := func(path string) any {
		data, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}
		var v any
		if err := json.Unmarshal(data, &v); err != nil {
			t.Fatalf("%s: %v", path, err)
		}
		return v
	}
	if !reflect.DeepEqual(decode(goldenPath), decode(gotPath)) {
		t.Fatalf("merged %s differs semantically from %s", gotPath, goldenPath)
	}
}

func diffText(want, got string) string {
	w, g := strings.Split(want, "\n"), strings.Split(got, "\n")
	var b strings.Builder
	for i := 0; i < len(w) || i < len(g); i++ {
		var x, y string
		if i < len(w) {
			x = w[i]
		}
		if i < len(g) {
			y = g[i]
		}
		mark := " "
		if x != y {
			mark = "!"
		}
		b.WriteString(mark + " want: " + x + "\n")
		b.WriteString(mark + "  got: " + y + "\n")
		if i > 40 {
			b.WriteString("... (truncated)\n")
			break
		}
	}
	return b.String()
}

func TestParseArgs(t *testing.T) {
	o, err := parseArgs([]string{"--label", "r", "--jvm", "a.json", "b.json", "--rs", "c.json"})
	if err != nil {
		t.Fatal(err)
	}
	if len(o.jvm) != 2 || o.jvm[1] != "b.json" || len(o.rs) != 1 {
		t.Fatalf("nargs collect: %+v", o)
	}
	o, err = parseArgs([]string{"--label=x", "--jvm=a.json", "--jvm=b.json", "--rs=c.json", "--margin=0.01", "--metrics=ins"})
	if err != nil {
		t.Fatal(err)
	}
	if o.label != "x" || len(o.jvm) != 2 || o.margin != 0.01 || o.metrics != "ins" {
		t.Fatalf("= form: %+v", o)
	}
	if _, err := parseArgs([]string{"--label", "x", "--jvm", "a", "--rs"}); err == nil {
		t.Fatal("dangling --rs must fail")
	}
	o, err = parseArgs([]string{"--label", "aot-ocaml", "--jvm", "o.json", "--rs", "a.json", "--allow-extra-challenger"})
	if err != nil {
		t.Fatal(err)
	}
	if !o.allowExtraChallenger {
		t.Fatalf("allowExtraChallenger should be true: %+v", o)
	}
}

func TestFormats(t *testing.T) {
	if got := fmtComma(1000000); got != "1,000,000" {
		t.Fatalf("fmtComma(1e6) = %q", got)
	}
	if got := fmtComma(999); got != "999" {
		t.Fatalf("fmtComma(999) = %q", got)
	}
	if got := fmtComma(0); got != "0" {
		t.Fatalf("fmtComma(0) = %q", got)
	}
	if got := fmt3(2.5); got != "2.500" {
		t.Fatalf("fmt3(2.5) = %q", got)
	}
}

func TestShort(t *testing.T) {
	if got := short(caseKey{"l", "s", "run"}); got != "l" {
		t.Fatalf("short run = %q", got)
	}
	if got := short(caseKey{"l", "s", "c"}); got != "l/c" {
		t.Fatalf("short case = %q", got)
	}
}

func writeLegReport(t *testing.T, path string, cases [][4]any) {
	t.Helper()
	results := make([]map[string]any, 0, len(cases))
	for _, c := range cases {
		results = append(results, map[string]any{
			"label":  c[0],
			"stem":   "solution",
			"script": "src/" + c[0].(string) + "/solution.clj",
			"case":   c[1],
			"ok":     true,
			"error":  nil,
			"runs":   []map[string]any{{"wall_s": 0.1}},
			"summary": map[string]any{
				"cpu_s":            map[string]any{"min": 0.1, "median": 0.1, "max": 0.1},
				"maxrss_kb":        map[string]any{"min": c[2], "median": c[2], "max": c[2]},
				"rss_exit_kb":      map[string]any{"min": c[2], "median": c[2], "max": c[2]},
				"pin_instructions": map[string]any{"min": c[3], "median": c[3], "max": c[3]},
			},
		})
	}
	doc := map[string]any{
		"failures": []string{},
		"missing":  []string{},
		"config":   map[string]any{"shard": "0/1", "repeat": 1},
		"results":  results,
	}
	data, err := json.MarshalIndent(doc, "", " ")
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, data, 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestAllowExtraChallenger(t *testing.T) {
	bin := cmdtest.Build(t, ".")
	work := t.TempDir()
	base := filepath.Join(work, "ocaml.json")
	chal := filepath.Join(work, "aot.json")
	disjoint := filepath.Join(work, "disjoint.json")
	summary := filepath.Join(work, "summary.md")

	writeLegReport(t, base, [][4]any{
		{"sort/quick", "case_0", 10000, 1000000},
	})
	writeLegReport(t, chal, [][4]any{
		{"sort/quick", "case_0", 9000, 900000},
		{"string/extra", "case_0", 9000, 900000},
	})
	writeLegReport(t, disjoint, [][4]any{
		{"string/other", "case_0", 9000, 900000},
	})

	// Strict default rejects challenger-only cases.
	stdout, code := cmdtest.Run(t, bin, ".",
		"--label", "aot-ocaml",
		"--base-name", "OCAML", "--challenger-name", "AOT",
		"--jvm", base, "--rs", chal,
		"--metrics", "mem,ins", "--margin", "0.15")
	if code != 1 || !strings.Contains(stdout, "leg mismatch (only-OCAML 0, only-AOT 1)") {
		t.Fatalf("strict mode mismatch output:\ncode=%d\n%s", code, stdout)
	}

	// Equal medians must fail an all-wins comparison.
	stdout, code = cmdtest.Run(t, bin, ".", "--label", "aot-ocaml", "--jvm", base, "--rs", base,
		"--metrics", "mem,ins", "--require-all-wins")
	if code != 1 || !strings.Contains(stdout, "1 MEM ties") || !strings.Contains(stdout, "1 INS ties") {
		t.Fatalf("expected strict ties to fail, code=%d:\n%s", code, stdout)
	}

	// --allow-extra-challenger passes when all base cases match and common cases win/tie.
	stdout, code = cmdtest.Run(t, bin, ".",
		"--label", "aot-ocaml",
		"--base-name", "OCAML", "--challenger-name", "AOT",
		"--jvm", base, "--rs", chal,
		"--allow-extra-challenger", "--require-all-wins",
		"--metrics", "mem,ins", "--margin", "0.15",
		"--summary-file", summary)
	if code != 0 || !strings.Contains(stdout, "GATE aot-ocaml: PASS") {
		t.Fatalf("allow-extra-challenger expected PASS, code=%d:\n%s", code, stdout)
	}
	sumBytes, err := os.ReadFile(summary)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(sumBytes), "note: skipped 1 AOT-only case(s) not present in OCAML") {
		t.Fatalf("summary missing skipped note:\n%s", string(sumBytes))
	}

	// Missing base case still fails even with --allow-extra-challenger.
	stdout, code = cmdtest.Run(t, bin, ".",
		"--label", "aot-ocaml",
		"--base-name", "OCAML", "--challenger-name", "AOT",
		"--jvm", chal, "--rs", base,
		"--allow-extra-challenger",
		"--metrics", "mem,ins", "--margin", "0.15")
	if code != 1 || !strings.Contains(stdout, "leg mismatch (only-OCAML 1)") {
		t.Fatalf("missing base case must still fail, code=%d:\n%s", code, stdout)
	}

	// Zero common cases still fails even with --allow-extra-challenger.
	stdout, code = cmdtest.Run(t, bin, ".",
		"--label", "aot-ocaml",
		"--base-name", "OCAML", "--challenger-name", "AOT",
		"--jvm", base, "--rs", disjoint,
		"--allow-extra-challenger",
		"--metrics", "mem,ins", "--margin", "0.15")
	if code != 1 || !strings.Contains(stdout, "no compared cases") {
		t.Fatalf("empty intersection must fail, code=%d:\n%s", code, stdout)
	}
}

func TestAllowExtraChallengerDirect(t *testing.T) {
	work := t.TempDir()
	base := filepath.Join(work, "ocaml.json")
	chal := filepath.Join(work, "aot.json")
	summary := filepath.Join(work, "summary.md")
	writeLegReport(t, base, [][4]any{{"sort/quick", "case_0", 10000, 1000000}})
	writeLegReport(t, chal, [][4]any{
		{"sort/quick", "case_0", 9000, 900000},
		{"string/extra", "case_0", 9000, 900000},
	})
	if code := run([]string{
		"--label", "aot-ocaml",
		"--base-name", "OCAML", "--challenger-name", "AOT",
		"--jvm", base, "--rs", chal,
		"--allow-extra-challenger",
		"--metrics", "mem,ins", "--margin", "0.15",
		"--summary-file", summary,
	}); code != 0 {
		t.Fatalf("in-process allow-extra-challenger exit = %d, want 0", code)
	}
	if code := run([]string{
		"--label", "aot-ocaml",
		"--base-name", "OCAML", "--challenger-name", "AOT",
		"--jvm", chal, "--rs", base,
		"--allow-extra-challenger",
		"--metrics", "mem,ins", "--margin", "0.15",
	}); code != 1 {
		t.Fatalf("in-process missing-base exit = %d, want 1", code)
	}
}

func TestMargin16PercentBoundary(t *testing.T) {
	work := t.TempDir()
	base := filepath.Join(work, "base.json")
	chal := filepath.Join(work, "challenger.json")
	writeLegReport(t, base, [][4]any{{"sort/quick", "case_0", 10000, 1000000}})
	bin := cmdtest.Build(t, ".")
	args := []string{
		"--label", "recipes",
		"--base-name", "python", "--challenger-name", "rs",
		"--jvm", base, "--rs", chal,
		"--metrics", "mem,ins", "--margin", "0.16",
	}

	writeLegReport(t, chal, [][4]any{{"sort/quick", "case_0", 11600, 1160000}})
	stdout, code := cmdtest.Run(t, bin, ".", args...)
	if code != 0 ||
		!strings.Contains(stdout, "MEM (median): rs wins 0, losses 0, ties 1") ||
		!strings.Contains(stdout, "INS (median): rs wins 0, losses 0, ties 1") {
		t.Fatalf("exactly 16%% over threshold should pass as ties, code=%d:\n%s", code, stdout)
	}

	writeLegReport(t, chal, [][4]any{{"sort/quick", "case_0", 11601, 1160001}})
	stdout, code = cmdtest.Run(t, bin, ".", args...)
	if code != 1 ||
		!strings.Contains(stdout, "MEM (median): rs wins 0, losses 1, ties 0") ||
		!strings.Contains(stdout, "INS (median): rs wins 0, losses 1, ties 0") {
		t.Fatalf("over 16%% threshold should fail, code=%d:\n%s", code, stdout)
	}
}

// writePinReport writes one leg whose cases carry a Pin count, or, for a
// nil count, the measure harness's Pin skip (null pin_instructions plus a
// pin_skipped reason, unless reason is "" for malformed data) (#277).
func writePinReport(t *testing.T, path string, cases [][4]any, reason string) {
	t.Helper()
	results := make([]map[string]any, 0, len(cases))
	for _, c := range cases {
		row := map[string]any{
			"label": c[0], "stem": "solution", "script": "src/" + c[0].(string) + "/solution.clj",
			"case": c[1], "ok": true, "error": nil,
			"runs": []map[string]any{{"wall_s": 0.1}},
			"summary": map[string]any{
				"maxrss_kb":        map[string]any{"min": c[2], "median": c[2], "max": c[2]},
				"rss_exit_kb":      map[string]any{"min": c[2], "median": c[2], "max": c[2]},
				"pin_instructions": nil,
			},
		}
		if c[3] != nil {
			row["summary"].(map[string]any)["pin_instructions"] = map[string]any{"min": c[3], "median": c[3], "max": c[3]}
		} else if reason != "" {
			row["pin_skipped"] = reason
		}
		results = append(results, row)
	}
	doc := map[string]any{"failures": []string{}, "missing": []string{},
		"config": map[string]any{"shard": "0/1", "repeat": 1}, "results": results}
	data, err := json.MarshalIndent(doc, "", " ")
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, data, 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestPinSkipped(t *testing.T) {
	work := t.TempDir()
	base := filepath.Join(work, "base.json")
	chal := filepath.Join(work, "chal.json")
	args := func(extra ...string) []string {
		return append([]string{"--label", "recipes", "--base-name", "PY", "--challenger-name", "RS",
			"--jvm", base, "--rs", chal, "--metrics", "mem,ins", "--margin", "0.15"}, extra...)
	}
	const timeout = "TIMEOUT (>1500s)"

	// Skipped on both sides: INS compares nothing (reported), MEM still does.
	writePinReport(t, base, [][4]any{{"tree/diameter", "case_7", 1000, nil}, {"sort/quick", "case_0", 1000, 500}}, timeout)
	writePinReport(t, chal, [][4]any{{"tree/diameter", "case_7", 900, nil}, {"sort/quick", "case_0", 900, 400}}, timeout)
	bin := cmdtest.Build(t, ".")
	stdout, code := cmdtest.Run(t, bin, ".", args()...)
	if code != 0 || !strings.Contains(stdout, "INS (median): RS wins 1, losses 0, ties 0, pin-skipped 1") ||
		!strings.Contains(stdout, "--- PIN-SKIPPED (1) ---") ||
		!strings.Contains(stdout, "tree/diameter/case_7 PY="+timeout+" RS="+timeout) ||
		!strings.Contains(stdout, "MEM (median): RS wins 2") {
		t.Fatalf("both-skipped: code=%d\n%s", code, stdout)
	}
	if code := run(args()); code != 0 {
		t.Fatalf("in-process both-skipped exit = %d, want 0", code)
	}

	// Skipped on the challenger alone: an INS loss (the base fit the Pin budget).
	writePinReport(t, base, [][4]any{{"tree/diameter", "case_7", 1000, 700}}, timeout)
	writePinReport(t, chal, [][4]any{{"tree/diameter", "case_7", 900, nil}}, timeout)
	if code := run(args()); code != 1 {
		t.Fatalf("challenger-skipped exit = %d, want 1", code)
	}
	stdout, code = cmdtest.Run(t, bin, ".", args()...)
	if code != 1 || !strings.Contains(stdout, "1 INS losses") ||
		!strings.Contains(stdout, "infx tree/diameter/case_7 PY=counted RS=pin-skipped") ||
		!strings.Contains(stdout, "worst RS ins ratio: infx (tree/diameter/case_7)") {
		t.Fatalf("challenger-skipped: code=%d\n%s", code, stdout)
	}

	// Skipped on the base alone: the challenger wins.
	writePinReport(t, base, [][4]any{{"tree/diameter", "case_7", 1000, nil}}, timeout)
	writePinReport(t, chal, [][4]any{{"tree/diameter", "case_7", 900, 700}}, timeout)
	if code := run(args()); code != 0 {
		t.Fatalf("base-skipped exit = %d, want 0", code)
	}

	// A null count without a skip reason is malformed data: exit 2.
	writePinReport(t, base, [][4]any{{"tree/diameter", "case_7", 1000, 700}}, "")
	writePinReport(t, chal, [][4]any{{"tree/diameter", "case_7", 900, nil}}, "")
	if code := run(args()); code != 2 {
		t.Fatalf("malformed exit = %d, want 2", code)
	}
}
