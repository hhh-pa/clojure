package main

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestParseJavaHome(t *testing.T) {
	got := parseJavaHome("Property settings:\n    java.home = /jdk/Contents/Home\n    java.version = 24\n")
	if got != "/jdk/Contents/Home" {
		t.Fatalf("parseJavaHome = %q", got)
	}
}

func TestRunMatrixUsesSelectedJDKAndRunsBothModes(t *testing.T) {
	dir := t.TempDir()
	jdkContents := filepath.Join(dir, "jdk", "Contents")
	javaHome := filepath.Join(jdkContents, "Home")
	java := filepath.Join(javaHome, "bin", "java")
	javac := filepath.Join(jdkContents, "bin", "javac")
	log := filepath.Join(dir, "calls.log")
	if err := os.MkdirAll(filepath.Dir(java), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Dir(javac), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(java, []byte(fmt.Sprintf(`#!/bin/sh
if [ "$1" = "-XshowSettings:properties" ]; then
  printf '    java.home = %s\n'
  exit 0
fi
printf 'java|%%s|%%s\n' "$PWD" "$*" >> "$JVM_MATRIX_LOG"
`, javaHome)), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(javac, []byte(`#!/bin/sh
printf 'javac|%s|%s\n' "$PWD" "$*" >> "$JVM_MATRIX_LOG"
`), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "asm-9.8.jar"), []byte("fixture"), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Setenv("JVM_MATRIX_LOG", log)

	if err := runMatrix(java, dir); err != nil {
		t.Fatal(err)
	}

	calls, err := os.ReadFile(log)
	if err != nil {
		t.Fatal(err)
	}
	text := string(calls)
	for _, want := range []string{
		"javac|" + dir + "|-cp " + filepath.Join(dir, "asm-9.8.jar") + " GenModes",
		"java|" + dir + "|-cp ." + string(os.PathListSeparator) + filepath.Join(dir, "asm-9.8.jar") + " GenModes",
		"javac|" + dir + "|RunModes.java",
		"java|" + dir + "|-cp . RunModes",
		"java|" + dir + "|-Xint -cp . RunModes",
	} {
		if !strings.Contains(text, want) {
			t.Errorf("missing invocation %q from:\n%s", want, text)
		}
	}
}
