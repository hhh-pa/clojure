// Command t1174-corpus-regen regenerates the reader differential corpus
// expectations with the locally built Clojure/JVM oracle.
package main

import (
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
)

func main() {
	outDir := filepath.Join(os.TempDir(), "t1174-corpus")
	if len(os.Args) > 2 {
		fmt.Fprintln(os.Stderr, "usage: t1174-corpus-regen [outdir]")
		os.Exit(2)
	}
	if len(os.Args) == 2 {
		outDir = os.Args[1]
	}
	if err := regenerate(outDir); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func regenerate(outDir string) error {
	root, err := repoRoot(".")
	if err != nil {
		return err
	}
	return regenerateAt(root, outDir)
}

func regenerateAt(root, outDir string) error {
	root, err := filepath.Abs(root)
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
	jar := filepath.Join(root, "target", "clojure-1.13.0-master-SNAPSHOT.jar")
	if _, err := os.Stat(jar); err != nil {
		return fmt.Errorf("missing %s", jar)
	}
	cp := strings.Join([]string{
		jar,
		filepath.Join(os.Getenv("HOME"), ".m2", "repository", "org", "clojure", "spec.alpha", "0.6.249", "spec.alpha-0.6.249.jar"),
		filepath.Join(os.Getenv("HOME"), ".m2", "repository", "org", "clojure", "core.specs.alpha", "0.6.133-alpha10", "core.specs.alpha-0.6.133-alpha10.jar"),
		filepath.Join(os.Getenv("HOME"), ".m2", "repository", "org", "clojure", "test.check", "1.1.3", "test.check-1.1.3.jar"),
	}, string(os.PathListSeparator))
	java := os.Getenv("JAVA")
	if java == "" {
		java = "java"
	}
	fmt.Println("== driver (DUMP=1 for the cross-check) ==")
	driverLog, err := os.Create(filepath.Join(outDir, "driver.log"))
	if err != nil {
		return err
	}
	driverErr, err := os.Create(filepath.Join(outDir, "driver.err"))
	if err != nil {
		driverLog.Close()
		return err
	}
	driver := filepath.Join(root, "rust", "crates", "clj-reader", "tests", "corpus", "driver.clj")
	cmd := exec.Command(java, "-cp", cp, "clojure.main", driver)
	cmd.Dir = root
	cmd.Env = withEnv(os.Environ(), "DUMP", "1")
	cmd.Env = withEnv(cmd.Env, "OUT", outDir)
	cmd.Stdout = io.MultiWriter(os.Stdout, driverLog)
	cmd.Stderr = driverErr
	runErr := cmd.Run()
	driverLog.Close()
	driverErr.Close()
	if runErr != nil {
		return fmt.Errorf("driver failed (%v); see %s", runErr, filepath.Join(outDir, "driver.err"))
	}
	fmt.Println("== cross-check vs docs/spec/t1174/probes outputs ==")
	checkLog, err := os.Create(filepath.Join(outDir, "check.log"))
	if err != nil {
		return err
	}
	check := filepath.Join(root, "rust", "crates", "clj-reader", "tests", "corpus", "check.clj")
	rawDump := filepath.Join(outDir, "raw-dump.edn")
	checkCmd := exec.Command(java, "-cp", cp, "clojure.main", check, rawDump)
	checkCmd.Dir = root
	checkCmd.Env = withEnv(os.Environ(), "OUT", outDir)
	checkCmd.Stdout = io.MultiWriter(os.Stdout, checkLog)
	checkCmd.Stderr = io.MultiWriter(os.Stdout, checkLog)
	checkErr := checkCmd.Run()
	checkLog.Close()
	if checkErr != nil {
		fmt.Fprintf(os.Stderr, "cross-check exited %v; see %s\n", checkErr, filepath.Join(outDir, "check.log"))
	}
	fmt.Printf("outputs in %s\n", outDir)
	return nil
}

func withEnv(env []string, key, value string) []string {
	prefix := key + "="
	out := make([]string, 0, len(env)+1)
	for _, entry := range env {
		if !strings.HasPrefix(entry, prefix) {
			out = append(out, entry)
		}
	}
	return append(out, prefix+value)
}

func repoRoot(start string) (string, error) {
	dir, err := filepath.Abs(start)
	if err != nil {
		return "", err
	}
	for {
		if isDirectory(filepath.Join(dir, "docs", "spec", "t1174")) &&
			isFile(filepath.Join(dir, "scripts", "ci", "go", "go.mod")) {
			return dir, nil
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			return "", fmt.Errorf("cannot find repository root from %s", start)
		}
		dir = parent
	}
}

func isDirectory(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.IsDir()
}

func isFile(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.Mode().IsRegular()
}
