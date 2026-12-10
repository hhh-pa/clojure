// Command jvm-matrix reproduces the fence-4b monitor-mode evidence.
package main

import (
	"fmt"
	"io"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
	"time"
)

const asmURL = "https://repo1.maven.org/maven2/org/ow2/asm/asm/9.8/asm-9.8.jar"

var javaHomeLine = regexp.MustCompile(`(?m)^\s*java\.home\s*=\s*(.+?)\s*$`)

func main() {
	java := "java"
	if len(os.Args) > 2 {
		fmt.Fprintln(os.Stderr, "usage: jvm-matrix [/path/to/java]")
		os.Exit(2)
	}
	if len(os.Args) == 2 {
		java = os.Args[1]
	}
	root, err := repoRoot(".")
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	dir := filepath.Join(root, "docs", "spec", "fence-4b-macroexpand", "probes", "jvm-matrix")
	if err := runMatrix(java, dir); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func runMatrix(java, dir string) error {
	jar := filepath.Join(dir, "asm-9.8.jar")
	if _, err := os.Stat(jar); os.IsNotExist(err) {
		if err := downloadASM(jar); err != nil {
			return err
		}
	}
	homeOutput, _ := exec.Command(java, "-XshowSettings:properties", "-version").CombinedOutput()
	javac := filepath.Join(filepath.Dir(parseJavaHome(string(homeOutput))), "bin", "javac")
	if info, err := os.Stat(javac); err != nil || info.IsDir() {
		javac = "javac"
	}
	if err := runInDir(dir, javac, "-cp", jar, "GenModes.java"); err != nil {
		return err
	}
	cp := "." + string(os.PathListSeparator) + jar
	if err := runInDir(dir, java, "-cp", cp, "GenModes"); err != nil {
		return err
	}
	if err := runInDir(dir, javac, "RunModes.java"); err != nil {
		return err
	}
	fmt.Println("== default ==")
	if err := runInDir(dir, java, "-cp", ".", "RunModes"); err != nil {
		return err
	}
	fmt.Println("== -Xint ==")
	return runInDir(dir, java, "-Xint", "-cp", ".", "RunModes")
}

func parseJavaHome(output string) string {
	m := javaHomeLine.FindStringSubmatch(output)
	if m == nil {
		return ""
	}
	return strings.TrimSpace(m[1])
}

func downloadASM(path string) error {
	client := &http.Client{Timeout: 60 * time.Second}
	resp, err := client.Get(asmURL)
	if err != nil {
		return fmt.Errorf("download ASM: %w", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return fmt.Errorf("download ASM: HTTP %s", resp.Status)
	}
	tmp := path + ".tmp"
	f, err := os.Create(tmp)
	if err != nil {
		return err
	}
	if _, err := io.Copy(f, resp.Body); err != nil {
		f.Close()
		os.Remove(tmp)
		return err
	}
	if err := f.Close(); err != nil {
		os.Remove(tmp)
		return err
	}
	return os.Rename(tmp, path)
}

func runInDir(dir, name string, args ...string) error {
	cmd := exec.Command(name, args...)
	cmd.Dir = dir
	cmd.Stdout, cmd.Stderr = os.Stdout, os.Stderr
	if err := cmd.Run(); err != nil {
		return fmt.Errorf("%s %s: %w", name, strings.Join(args, " "), err)
	}
	return nil
}

func repoRoot(start string) (string, error) {
	dir, err := filepath.Abs(start)
	if err != nil {
		return "", err
	}
	for {
		if isDir(filepath.Join(dir, "docs", "spec", "fence-4b-macroexpand")) &&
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

func isDir(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.IsDir()
}

func isFile(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.Mode().IsRegular()
}
