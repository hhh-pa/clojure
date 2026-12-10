package main

import (
	"bytes"
	"os"
	"path/filepath"
	"testing"
)

func TestRunJavaReportsExitCodeAndOutput(t *testing.T) {
	java := filepath.Join(t.TempDir(), "java")
	writeExecutable(t, java, "#!/bin/sh\nprintf 'oracle output\\n'\nprintf 'oracle error\\n' >&2\nexit 7\n")
	var stdout, stderr bytes.Buffer

	code, err := runJava(java, "classpath", "probe.clj", &stdout, &stderr)
	if code != 7 || err == nil {
		t.Fatalf("runJava = (%d, %v), want a reported exit 7", code, err)
	}
	if stdout.String() != "oracle output\n" || stderr.String() != "oracle error\n" {
		t.Fatalf("runJava output = (%q, %q)", stdout.String(), stderr.String())
	}
}

func TestRunJavaFileCapturesBothStreams(t *testing.T) {
	dir := t.TempDir()
	java := filepath.Join(dir, "java")
	writeExecutable(t, java, "#!/bin/sh\nprintf 'stdout\\n'\nprintf 'stderr\\n' >&2\nexit 0\n")
	out := filepath.Join(dir, "probe.out")

	code, err := runJavaFile(java, "classpath", "probe.clj", out)
	if code != 0 || err != nil {
		t.Fatalf("runJavaFile = (%d, %v), want success", code, err)
	}
	got, err := os.ReadFile(out)
	if err != nil {
		t.Fatal(err)
	}
	if string(got) != "stdout\nstderr\n" {
		t.Fatalf("captured output = %q", got)
	}
}

func TestReproduceWritesAllOutputsAndReportsExpectedExitCodes(t *testing.T) {
	java := filepath.Join(t.TempDir(), "java")
	writeExecutable(t, java, `#!/bin/sh
case "$*" in
  *probe3.clj*) printf 'expected nonzero\n'; exit 1 ;;
  *probe-all.clj*) printf 'deliberate reader error\n' >&2; exit 7 ;;
  *) printf 'oracle output\n' ;;
esac
`)
	t.Setenv("JAVA", java)
	t.Setenv("HOME", t.TempDir())
	outDir := filepath.Join(t.TempDir(), "probe-output")

	if err := reproduce(outDir); err != nil {
		t.Fatal(err)
	}

	for _, name := range []string{"probe.out", "probe-all.out", "probe3.out", "probe37.out"} {
		if _, err := os.Stat(filepath.Join(outDir, name)); err != nil {
			t.Errorf("%s was not produced: %v", name, err)
		}
	}
	files, err := filepath.Glob(filepath.Join(outDir, "*.out"))
	if err != nil {
		t.Fatal(err)
	}
	if len(files) != len(probeCases)+1 {
		t.Fatalf("produced %d .out files, want %d", len(files), len(probeCases)+1)
	}
}

func writeExecutable(t *testing.T, path, body string) {
	t.Helper()
	if err := os.WriteFile(path, []byte(body), 0o755); err != nil {
		t.Fatal(err)
	}
}
