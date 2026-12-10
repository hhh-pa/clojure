package main

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestRegeneratePassesOutputDirectoryToOracleCommands(t *testing.T) {
	root, outDir, javaLog := corpusFixture(t)
	t.Setenv("JAVA", javaFixture(t.TempDir(), ""))
	t.Setenv("JAVA_LOG", javaLog)
	t.Setenv("HOME", t.TempDir())
	t.Setenv("DUMP", "")

	if err := regenerateAt(root, outDir); err != nil {
		t.Fatal(err)
	}

	calls, err := os.ReadFile(javaLog)
	if err != nil {
		t.Fatal(err)
	}
	lines := strings.Split(strings.TrimSpace(string(calls)), "\n")
	if len(lines) != 2 {
		t.Fatalf("Java calls = %q, want driver and cross-check", calls)
	}
	if !strings.Contains(lines[0], "|1|"+outDir+"|") || !strings.Contains(lines[0], "driver.clj") {
		t.Fatalf("driver call did not receive DUMP and OUT: %q", lines[0])
	}
	if !strings.Contains(lines[1], "|"+outDir+"|") || !strings.Contains(lines[1], "check.clj") {
		t.Fatalf("cross-check call did not receive OUT: %q", lines[1])
	}
	for _, name := range []string{"driver.log", "driver.err", "check.log"} {
		if _, err := os.Stat(filepath.Join(outDir, name)); err != nil {
			t.Errorf("%s was not created: %v", name, err)
		}
	}
}

func TestRegenerateStopsWhenDriverFails(t *testing.T) {
	root, outDir, javaLog := corpusFixture(t)
	t.Setenv("JAVA", javaFixture(t.TempDir(), "exit 3"))
	t.Setenv("JAVA_LOG", javaLog)
	t.Setenv("HOME", t.TempDir())

	err := regenerateAt(root, outDir)
	if err == nil || !strings.Contains(err.Error(), "driver failed") {
		t.Fatalf("regenerateAt error = %v, want driver failure", err)
	}
	calls, readErr := os.ReadFile(javaLog)
	if readErr != nil {
		t.Fatal(readErr)
	}
	if strings.Count(string(calls), "\n") != 1 {
		t.Fatalf("cross-check ran after driver failure: %q", calls)
	}
}

func corpusFixture(t *testing.T) (root, outDir, javaLog string) {
	t.Helper()
	root = t.TempDir()
	jar := filepath.Join(root, "target", "clojure-1.13.0-master-SNAPSHOT.jar")
	if err := os.MkdirAll(filepath.Dir(jar), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(jar, []byte("fixture"), 0o644); err != nil {
		t.Fatal(err)
	}
	outDir = filepath.Join(t.TempDir(), "corpus-out")
	javaLog = filepath.Join(t.TempDir(), "java.log")
	return root, outDir, javaLog
}

func javaFixture(dir, driverAction string) string {
	path := filepath.Join(dir, "java")
	body := fmt.Sprintf(`#!/bin/sh
printf '%%s|%%s|%%s|%%s\n' "$PWD" "${DUMP:-}" "$OUT" "$*" >> "$JAVA_LOG"
case "$*" in
  *driver.clj*) %s ;;
  *check.clj*) printf 'cross-check output\n' ;;
esac
`, driverAction)
	if err := os.WriteFile(path, []byte(body), 0o755); err != nil {
		panic(err)
	}
	return path
}
