package main

import (
	"crypto/sha256"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestSetupUsesCachedInstrumentation(t *testing.T) {
	instrumentDir := t.TempDir()
	pin := filepath.Join(instrumentDir, pinTopDir, "pin")
	tool := filepath.Join(instrumentDir, "toolbuild", "obj-intel64", "inscount.so")
	writeExecutable(t, pin, "#!/bin/sh\n[ \"$1\" = \"-version\" ]\n")
	writeFile(t, tool, "cached tool")
	githubEnv := filepath.Join(t.TempDir(), "github-env")
	t.Setenv("INSTRUMENTATION_DIR", instrumentDir)
	t.Setenv("GITHUB_ENV", githubEnv)

	if err := setup(); err != nil {
		t.Fatal(err)
	}

	got, err := os.ReadFile(githubEnv)
	if err != nil {
		t.Fatal(err)
	}
	want := fmt.Sprintf("INSTRUMENTATION_BIN=%s\nINSTRUMENTATION_TOOL=%s\n", pin, tool)
	if string(got) != want {
		t.Fatalf("GITHUB_ENV = %q, want %q", got, want)
	}
}

func TestSetupDownloadsVerifiesAndBuildsInstrumentation(t *testing.T) {
	instrumentDir := t.TempDir()
	fakeBin := t.TempDir()
	writeExecutable(t, filepath.Join(fakeBin, "g++"), "#!/bin/sh\nexit 0\n")
	writeExecutable(t, filepath.Join(fakeBin, "make"), `#!/bin/sh
build=$2
mkdir -p "$build/obj-intel64"
printf 'fake tool' > "$build/obj-intel64/inscount.so"
`)
	writeExecutable(t, filepath.Join(fakeBin, "tar"), fmt.Sprintf(`#!/bin/sh
dir=$4
mkdir -p "$dir/%s"
printf '#!/bin/sh\nexit 0\n' > "$dir/%s/pin"
chmod +x "$dir/%s/pin"
`, pinTopDir, pinTopDir, pinTopDir))
	t.Setenv("PATH", fakeBin+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv("INSTRUMENTATION_DIR", instrumentDir)

	archive := []byte("verified fake archive")
	sum := sha256.Sum256(archive)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write(archive)
	}))
	defer server.Close()
	t.Setenv("PIN_URL", server.URL)
	t.Setenv("PIN_SHA256", fmt.Sprintf("%x", sum))

	githubEnv := filepath.Join(t.TempDir(), "github-env")
	t.Setenv("GITHUB_ENV", githubEnv)
	if err := setup(); err != nil {
		t.Fatal(err)
	}

	pin := filepath.Join(instrumentDir, pinTopDir, "pin")
	tool := filepath.Join(instrumentDir, "toolbuild", "obj-intel64", "inscount.so")
	if !executable(pin) || !regularFile(tool) {
		t.Fatalf("setup did not install validated artifacts: pin=%t tool=%t", executable(pin), regularFile(tool))
	}
	if _, err := os.Stat(filepath.Join(instrumentDir, "pin-kit.tar.gz")); !os.IsNotExist(err) {
		t.Fatalf("downloaded archive was not removed: %v", err)
	}
	env, err := os.ReadFile(githubEnv)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(env), "INSTRUMENTATION_BIN="+pin+"\n") ||
		!strings.Contains(string(env), "INSTRUMENTATION_TOOL="+tool+"\n") {
		t.Fatalf("GITHUB_ENV missing installed paths: %q", env)
	}
}

func TestSetupRejectsChecksumMismatch(t *testing.T) {
	instrumentDir := t.TempDir()
	fakeBin := t.TempDir()
	writeExecutable(t, filepath.Join(fakeBin, "g++"), "#!/bin/sh\nexit 0\n")
	writeExecutable(t, filepath.Join(fakeBin, "make"), "#!/bin/sh\nexit 0\n")
	t.Setenv("PATH", fakeBin+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv("INSTRUMENTATION_DIR", instrumentDir)

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write([]byte("bad archive"))
	}))
	defer server.Close()
	t.Setenv("PIN_URL", server.URL)
	t.Setenv("PIN_SHA256", strings.Repeat("0", sha256.Size*2))

	err := setup()
	if err == nil || !strings.Contains(err.Error(), "kit checksum mismatch") {
		t.Fatalf("setup error = %v, want checksum mismatch", err)
	}
	if _, err := os.Stat(filepath.Join(instrumentDir, pinTopDir)); !os.IsNotExist(err) {
		t.Fatalf("checksum mismatch extracted an archive: %v", err)
	}
}

func TestSetupDoesNotExportPathsWhenToolBuildFails(t *testing.T) {
	instrumentDir := t.TempDir()
	fakeBin := t.TempDir()
	writeExecutable(t, filepath.Join(fakeBin, "g++"), "#!/bin/sh\nexit 0\n")
	writeExecutable(t, filepath.Join(fakeBin, "make"), "#!/bin/sh\necho forced build failure >&2\nexit 1\n")
	writeExecutable(t, filepath.Join(fakeBin, "tar"), fmt.Sprintf(`#!/bin/sh
dir=$4
mkdir -p "$dir/%s"
printf '#!/bin/sh\nexit 0\n' > "$dir/%s/pin"
chmod +x "$dir/%s/pin"
`, pinTopDir, pinTopDir, pinTopDir))
	t.Setenv("PATH", fakeBin+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv("INSTRUMENTATION_DIR", instrumentDir)

	archive := []byte("verified fake archive")
	sum := sha256.Sum256(archive)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write(archive)
	}))
	defer server.Close()
	t.Setenv("PIN_URL", server.URL)
	t.Setenv("PIN_SHA256", fmt.Sprintf("%x", sum))
	githubEnv := filepath.Join(t.TempDir(), "github-env")
	t.Setenv("GITHUB_ENV", githubEnv)

	err := setup()
	if err == nil || !strings.Contains(err.Error(), "tool build failed") {
		t.Fatalf("setup error = %v, want tool build failure", err)
	}
	if _, err := os.Stat(githubEnv); !os.IsNotExist(err) {
		t.Fatalf("failed setup exported paths: %v", err)
	}
}

func writeExecutable(t *testing.T, path, body string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(body), 0o755); err != nil {
		t.Fatal(err)
	}
}

func writeFile(t *testing.T, path, body string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}
}
