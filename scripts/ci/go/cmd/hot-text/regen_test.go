package main

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestRegenRunRestoresOrderAndWritesGeneratedOutput(t *testing.T) {
	root, order := hotTextFixture(t)
	fakeBin := t.TempDir()
	writeHotTextExecutable(t, filepath.Join(fakeBin, "cargo"), `#!/bin/sh
mkdir -p target/release
cat > target/release/clojure-rs <<'EOF'
#!/bin/sh
exit 0
EOF
chmod +x target/release/clojure-rs
`)
	writeHotTextExecutable(t, filepath.Join(fakeBin, "valgrind"), `#!/bin/sh
for arg do
  case "$arg" in --callgrind-out-file=*) profile=${arg#*=};; esac
done
printf 'ob=./clojure-rs\nfn=hot_fn\n1 2\n' > "$profile"
`)
	t.Setenv("PATH", fakeBin+string(os.PathListSeparator)+os.Getenv("PATH"))
	inRoot(t, root)

	if err := regenRun([]string{"rust", "out.ld"}); err != nil {
		t.Fatal(err)
	}

	assertFile(t, order, "original linker order\n", 0o640)
	generated, err := os.ReadFile(filepath.Join(root, "out.ld"))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(generated), "hot_fn") {
		t.Fatalf("generated order does not contain profiled function: %s", generated)
	}
}

func TestRegenRunRestoresOrderWhenBuildFails(t *testing.T) {
	root, order := hotTextFixture(t)
	fakeBin := t.TempDir()
	writeHotTextExecutable(t, filepath.Join(fakeBin, "cargo"), "#!/bin/sh\necho forced failure >&2\nexit 1\n")
	t.Setenv("PATH", fakeBin+string(os.PathListSeparator)+os.Getenv("PATH"))
	inRoot(t, root)

	err := regenRun([]string{"rust"})
	if err == nil || !strings.Contains(err.Error(), "cargo build failed") {
		t.Fatalf("regenRun error = %v, want cargo build failure", err)
	}
	assertFile(t, order, "original linker order\n", 0o640)
}

func TestRegenRunRestoresOrderWhenBuildIsCanceled(t *testing.T) {
	root, order := hotTextFixture(t)
	fakeBin := t.TempDir()
	writeHotTextExecutable(t, filepath.Join(fakeBin, "cargo"), "#!/bin/sh\nexit 0\n")
	t.Setenv("PATH", fakeBin+string(os.PathListSeparator)+os.Getenv("PATH"))
	inRoot(t, root)
	previousContext := commandContext
	ctx, cancel := context.WithCancel(context.Background())
	commandContext = ctx
	cancel()
	t.Cleanup(func() { commandContext = previousContext })

	err := regenRun([]string{"rust"})
	if err == nil || !strings.Contains(err.Error(), "cargo build failed") {
		t.Fatalf("regenRun error = %v, want canceled build", err)
	}
	assertFile(t, order, "original linker order\n", 0o640)
}

func TestRegenAOTRestoresOrderAndLayoutWhenBuildFails(t *testing.T) {
	root, order := hotTextFixture(t)
	layout := filepath.Join(root, "rust", "aot-layout.dat")
	if err := os.WriteFile(layout, []byte("original layout\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	fakeBin := t.TempDir()
	writeHotTextExecutable(t, filepath.Join(fakeBin, "cargo"), "#!/bin/sh\necho forced failure >&2\nexit 1\n")
	t.Setenv("PATH", fakeBin+string(os.PathListSeparator)+os.Getenv("PATH"))
	inRoot(t, root)

	err := regenAOT([]string{"rust", "order.out", "layout.out"})
	if err == nil || !strings.Contains(err.Error(), "cargo build failed") {
		t.Fatalf("regenAOT error = %v, want cargo build failure", err)
	}
	assertFile(t, order, "original linker order\n", 0o640)
	assertFile(t, layout, "original layout\n", 0o600)
	for _, path := range []string{"order.out", "layout.out"} {
		if _, err := os.Stat(filepath.Join(root, path)); !os.IsNotExist(err) {
			t.Errorf("%s unexpectedly created after failed build: %v", path, err)
		}
	}
}

func TestRegenAOTRestoresEmbeddedInputsAndWritesExternalOutputs(t *testing.T) {
	root, _ := hotTextFixture(t)
	aotOrder := filepath.Join(root, "rust", "hot-text-aot.ld")
	if err := os.WriteFile(aotOrder, []byte("original AOT order\n"), 0o640); err != nil {
		t.Fatal(err)
	}
	fakeBin := t.TempDir()
	writeHotTextExecutable(t, filepath.Join(fakeBin, "cargo"), `#!/bin/sh
mkdir -p target/release
cat > target/release/clojure-rs <<'EOF'
#!/bin/sh
if [ "$1" = "build" ] && [ "$2" = "--help" ]; then
  echo --keep-symbols
  exit 0
fi
out=
while [ "$#" -gt 0 ]; do
  if [ "$1" = "-o" ]; then
    shift
    out=$1
  fi
  shift
done
[ -n "$out" ] || exit 2
printf '#!/bin/sh\nexit 0\n' > "$out"
chmod +x "$out"
EOF
chmod +x target/release/clojure-rs
`)
	writeHotTextExecutable(t, filepath.Join(fakeBin, "valgrind"), `#!/bin/sh
for arg do
  case "$arg" in --callgrind-out-file=*) profile=${arg#*=};; esac
done
printf 'ob=./prog\nfn=main\n1 2\n' > "$profile"
`)
	writeHotTextExecutable(t, filepath.Join(fakeBin, "cc"), `#!/bin/sh
case "$1" in
  -print-file-name=*) printf '%s\n' "${1#*=}" ;;
esac
`)
	writeHotTextExecutable(t, filepath.Join(fakeBin, "nm"), `#!/bin/sh
printf '00000000 0000002a T main\n'
`)
	t.Setenv("PATH", fakeBin+string(os.PathListSeparator)+os.Getenv("PATH"))
	inRoot(t, root)
	outOrder := filepath.Join(root, "generated.ld")
	outLayout := filepath.Join(root, "generated.dat")

	if err := regenAOT([]string{"rust", outOrder, outLayout}); err != nil {
		t.Fatal(err)
	}

	assertFile(t, aotOrder, "original AOT order\n", 0o640)
	if _, err := os.Stat(filepath.Join(root, "rust", "aot-layout.dat")); !os.IsNotExist(err) {
		t.Fatalf("previously missing embedded layout was not restored: %v", err)
	}
	order, err := os.ReadFile(outOrder)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(order), "    *(.text*.main)\n") {
		t.Fatalf("AOT order missing profiled function:\n%s", order)
	}
	layout, err := os.ReadFile(outLayout)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(layout), "G main 42\n") ||
		!strings.Contains(string(layout), "P one\nT +\nF 0\n") {
		t.Fatalf("AOT layout missing size/token/profile data:\n%s", layout)
	}
}

func TestBackupRestorePreservesModeAndRemovesNewFiles(t *testing.T) {
	dir := t.TempDir()
	existing := filepath.Join(dir, "existing")
	if err := os.WriteFile(existing, []byte("before"), 0o600); err != nil {
		t.Fatal(err)
	}
	backup, err := saveFile(existing)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(existing, []byte("after"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := backup.restore(); err != nil {
		t.Fatal(err)
	}
	assertFile(t, existing, "before", 0o600)

	missing := filepath.Join(dir, "new")
	backup, err = saveFile(missing)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(missing, []byte("temporary"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := backup.restore(); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(missing); !os.IsNotExist(err) {
		t.Fatalf("restore left a previously absent file behind: %v", err)
	}
}

func hotTextFixture(t *testing.T) (root, order string) {
	t.Helper()
	root = t.TempDir()
	hotDir := filepath.Join(root, "scripts", "bench", "hot-text")
	if err := os.MkdirAll(filepath.Join(hotDir, "workloads"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(root, "rust"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(hotDir, "workloads", "one.clj"), []byte("(+ 1 2)\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	order = filepath.Join(root, "rust", "hot-text.ld")
	if err := os.WriteFile(order, []byte("original linker order\n"), 0o640); err != nil {
		t.Fatal(err)
	}
	return root, order
}

func inRoot(t *testing.T, root string) {
	t.Helper()
	previous, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	if err := os.Chdir(root); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := os.Chdir(previous); err != nil {
			t.Errorf("restore working directory: %v", err)
		}
	})
}

func writeHotTextExecutable(t *testing.T, path, body string) {
	t.Helper()
	if err := os.WriteFile(path, []byte(body), 0o755); err != nil {
		t.Fatal(err)
	}
}

func assertFile(t *testing.T, path, want string, mode os.FileMode) {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	info, err := os.Stat(path)
	if err != nil {
		t.Fatal(err)
	}
	if string(data) != want || info.Mode().Perm() != mode {
		t.Fatalf("%s = (%q, %04o), want (%q, %04o)", path, data, info.Mode().Perm(), want, mode)
	}
}
