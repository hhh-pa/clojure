// Command t1174-probe reproduces the S2 Clojure/JVM oracle probes.
package main

import (
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
)

var probeCases = []struct {
	name string
	want int
}{
	{"probe.clj", 0},
	{"probe3.clj", 1},
	{"probe4.clj", 0}, {"probe5.clj", 0}, {"probe6.clj", 0}, {"probe7.clj", 0},
	{"probe8.clj", 0}, {"probe9.clj", 0}, {"probe10.clj", 0}, {"probe11.clj", 0},
	{"probe12.clj", 0}, {"probe13.clj", 0}, {"probe14.clj", 0}, {"probe15.clj", 0},
	{"probe16.clj", 0}, {"probe17.clj", 0}, {"probe18.clj", 0}, {"probe19.clj", 0},
	{"probe20.clj", 0}, {"probe21.clj", 0}, {"probe22.clj", 0}, {"probe23.clj", 0},
	{"probe24.clj", 0}, {"probe25.clj", 0}, {"probe26.clj", 0}, {"probe27.clj", 0},
	{"probe28.clj", 0}, {"probe29.clj", 0}, {"probe30.clj", 0}, {"probe31.clj", 0},
	{"probe32.clj", 0}, {"probe33.clj", 0}, {"probe34.clj", 0}, {"probe35.clj", 0},
	{"probe36.clj", 0}, {"probe37.clj", 0},
}

func main() {
	outDir := filepath.Join(os.TempDir(), "t1174-repro")
	if len(os.Args) > 2 {
		fmt.Fprintln(os.Stderr, "usage: t1174-probe [outdir]")
		os.Exit(2)
	}
	if len(os.Args) == 2 {
		outDir = os.Args[1]
	}
	if err := reproduce(outDir); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func reproduce(outDir string) error {
	root, err := repoRoot(".")
	if err != nil {
		return err
	}
	if !filepath.IsAbs(outDir) {
		outDir = filepath.Join(root, outDir)
	}
	outDir, err = filepath.Abs(outDir)
	if err != nil {
		return err
	}
	if err := os.MkdirAll(outDir, 0o755); err != nil {
		return err
	}
	probeDir := filepath.Join(root, "docs", "spec", "t1174", "probes")
	cp := strings.Join([]string{
		filepath.Join(root, "target", "clojure-1.13.0-master-SNAPSHOT.jar"),
		filepath.Join(os.Getenv("HOME"), ".m2", "repository", "org", "clojure", "spec.alpha", "0.6.249", "spec.alpha-0.6.249.jar"),
		filepath.Join(os.Getenv("HOME"), ".m2", "repository", "org", "clojure", "core.specs.alpha", "0.6.133-alpha10", "core.specs.alpha-0.6.133-alpha10.jar"),
		filepath.Join(os.Getenv("HOME"), ".m2", "repository", "org", "clojure", "test.check", "1.1.3", "test.check-1.1.3.jar"),
	}, string(os.PathListSeparator))
	java := os.Getenv("JAVA")
	if java == "" {
		java = "java"
	}
	failed := false
	runCase := func(c struct {
		name string
		want int
	}) error {
		code, err := runJavaFile(java, cp, filepath.Join(probeDir, c.name), filepath.Join(outDir, strings.TrimSuffix(c.name, ".clj")+".out"))
		if code < 0 {
			return fmt.Errorf("run %s: %w", c.name, err)
		}
		if code != c.want {
			fmt.Printf("UNEXPECTED exit %d (want %d): %s\n", code, c.want, strings.TrimSuffix(c.name, ".clj"))
			failed = true
		} else {
			fmt.Printf("ok (%d): %s\n", code, strings.TrimSuffix(c.name, ".clj"))
		}
		return nil
	}
	if err := runCase(probeCases[0]); err != nil {
		return err
	}
	combined, err := os.ReadFile(filepath.Join(probeDir, "probe.clj"))
	if err != nil {
		return err
	}
	next, err := os.ReadFile(filepath.Join(probeDir, "probe2.clj"))
	if err != nil {
		return err
	}
	allPath := filepath.Join(outDir, "probe-all.clj")
	if err := os.WriteFile(allPath, append(combined, next...), 0o644); err != nil {
		return err
	}
	allOut, err := os.Create(filepath.Join(outDir, "probe-all.out"))
	if err != nil {
		return err
	}
	code, runErr := runJava(java, cp, allPath, allOut, allOut)
	allOut.Close()
	if runErr == nil {
		fmt.Printf("UNEXPECTED exit %d (want nonzero): probe-all\n", code)
		failed = true
	} else if code < 0 {
		return fmt.Errorf("run probe-all: %w", runErr)
	} else {
		fmt.Printf("ok (exit %d): probe-all (probe2 ends in a deliberate reader error)\n", code)
	}
	for _, c := range probeCases[1:] {
		if err := runCase(c); err != nil {
			return err
		}
	}
	fmt.Printf("outputs in %s (gensym ids, @hex suffixes, and inst dates vary run to run)\n", outDir)
	// Match the original probe helper: report all unexpected exit codes
	// without converting the oracle run into a gate.
	_ = failed
	return nil
}

func runJavaFile(java, cp, script, out string) (int, error) {
	f, err := os.Create(out)
	if err != nil {
		return -1, err
	}
	defer f.Close()
	return runJava(java, cp, script, f, f)
}

func runJava(java, cp, script string, stdout, stderr io.Writer) (int, error) {
	cmd := exec.Command(java, "-cp", cp, "clojure.main", script)
	cmd.Stdout, cmd.Stderr = stdout, stderr
	err := cmd.Run()
	if err == nil {
		return 0, nil
	}
	if exit, ok := err.(*exec.ExitError); ok {
		return exit.ExitCode(), err
	}
	return -1, err
}

func repoRoot(start string) (string, error) {
	dir, err := filepath.Abs(start)
	if err != nil {
		return "", err
	}
	for {
		if fileExists(filepath.Join(dir, "docs", "spec", "t1174")) &&
			fileExists(filepath.Join(dir, "scripts", "ci", "go", "go.mod")) {
			return dir, nil
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			return "", fmt.Errorf("cannot find repository root from %s", start)
		}
		dir = parent
	}
}

func fileExists(path string) bool {
	_, err := os.Stat(path)
	return err == nil
}
