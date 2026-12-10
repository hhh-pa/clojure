package main

import (
	"os"
	"path/filepath"
	"reflect"
	"testing"
	"time"
)

func TestNormalizeLines(t *testing.T) {
	input := []byte("first \t\r\nsecond\u2028third\v")
	got := normalizeLines(input)
	want := []string{"first", "second", "third"}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("normalizeLines = %#v, want %#v", got, want)
	}
}

func TestRootedPath(t *testing.T) {
	if got, want := rootedPath("/repo", "rust/target/clojure-rs"), "/repo/rust/target/clojure-rs"; got != want {
		t.Fatalf("rootedPath = %q, want %q", got, want)
	}
	if got, want := rootedPath("/repo", "/tmp/clojure-rs"), "/tmp/clojure-rs"; got != want {
		t.Fatalf("rootedPath absolute = %q, want %q", got, want)
	}
}

func TestParseTimeoutAcceptsLegacySecondsAndGoDurations(t *testing.T) {
	for input, want := range map[string]time.Duration{
		"3600":   time.Hour,
		"0.25":   250 * time.Millisecond,
		"1h":     time.Hour,
		"1500ms": 1500 * time.Millisecond,
	} {
		got, err := parseTimeout(input)
		if err != nil || got != want {
			t.Errorf("parseTimeout(%q) = (%s, %v), want %s", input, got, err, want)
		}
	}
	for _, input := range []string{"", "NaN", "Inf", "not-a-timeout"} {
		if _, err := parseTimeout(input); err == nil {
			t.Errorf("parseTimeout(%q) unexpectedly succeeded", input)
		}
	}
}

func TestRunOneChecksOutputAndNormalizesLineWhitespace(t *testing.T) {
	binary, testCase := perfFixture(t, "#!/bin/sh\ncat >/dev/null\nprintf 'expected \\t\\r\\nsecond  \\n'\n", "expected\nsecond\n")

	ok, _, message, err := runOne(binary, "program.clj", testCase, time.Second)
	if err != nil || !ok || message != "OK" {
		t.Fatalf("runOne = (%t, %q, %v), want success", ok, message, err)
	}
}

func TestRunOneReportsMismatchAndProcessFailure(t *testing.T) {
	binary, testCase := perfFixture(t, "#!/bin/sh\ncat >/dev/null\nprintf 'different\\n'\n", "expected\n")
	ok, _, message, err := runOne(binary, "program.clj", testCase, time.Second)
	if err != nil || ok || message != "OUTPUT-DIFF" {
		t.Fatalf("mismatch runOne = (%t, %q, %v)", ok, message, err)
	}

	binary = writePerfExecutable(t, filepath.Dir(binary), "#!/bin/sh\ncat >/dev/null\nprintf 'failure' >&2\nexit 7\n")
	ok, _, message, err = runOne(binary, "program.clj", testCase, time.Second)
	if err != nil || ok || message != `rc=7 b'failure'` {
		t.Fatalf("failed runOne = (%t, %q, %v)", ok, message, err)
	}
}

func TestPythonBytesReprMatchesDiagnosticFormat(t *testing.T) {
	for _, test := range []struct {
		in   []byte
		want string
	}{
		{[]byte("plain"), `b'plain'`},
		{[]byte("can't"), `b"can't"`},
		{[]byte("a'b\"c"), `b'a\'b"c'`},
		{[]byte{'a', '\n', 0xff}, `b'a\n\xff'`},
	} {
		if got := pythonBytesRepr(test.in); got != test.want {
			t.Errorf("pythonBytesRepr(%q) = %q, want %q", test.in, got, test.want)
		}
	}
}

func TestRunOneEnforcesTimeout(t *testing.T) {
	binary, testCase := perfFixture(t, "#!/bin/sh\nwhile :; do :; done\n", "unused\n")
	ok, elapsed, message, err := runOne(binary, "program.clj", testCase, 20*time.Millisecond)
	if err != nil || ok || message != "TIMEOUT" {
		t.Fatalf("timeout runOne = (%t, %q, %v)", ok, message, err)
	}
	if elapsed != 20*time.Millisecond {
		t.Fatalf("timeout duration = %s, want configured timeout", elapsed)
	}
}

func perfFixture(t *testing.T, program, expected string) (binary, testCase string) {
	t.Helper()
	dir := t.TempDir()
	binary = writePerfExecutable(t, dir, program)
	testCase = filepath.Join(dir, "test_case_1")
	if err := os.MkdirAll(testCase, 0o755); err != nil {
		t.Fatal(err)
	}
	for name, content := range map[string]string{
		"input.txt":  "input\n",
		"output.txt": expected,
	} {
		if err := os.WriteFile(filepath.Join(testCase, name), []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	return binary, testCase
}

func writePerfExecutable(t *testing.T, dir, content string) string {
	t.Helper()
	path := filepath.Join(dir, "fake-clojure-rs")
	if err := os.WriteFile(path, []byte(content), 0o755); err != nil {
		t.Fatal(err)
	}
	return path
}
