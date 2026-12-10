// Command t1174-normalize strips nondeterministic JVM REPL banner and prompt
// lines from a saved transcript.
package main

import (
	"bufio"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"strings"
)

var prompt = regexp.MustCompile(`^([\p{L}\p{N}_\.!?*+<>=/$-]+)=> ?`)

func main() {
	if len(os.Args) != 2 {
		fmt.Fprintln(os.Stderr, "usage: t1174-normalize EXPECTED.jvm.out")
		os.Exit(2)
	}
	input := os.Args[1]
	if !filepath.IsAbs(input) {
		if _, err := os.Stat(input); os.IsNotExist(err) {
			if root, rootErr := repoRoot("."); rootErr == nil {
				candidate := filepath.Join(root, input)
				if _, err := os.Stat(candidate); err == nil {
					input = candidate
				}
			}
		}
	}
	f, err := os.Open(input)
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	defer f.Close()
	if err := normalize(f, os.Stdout); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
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

func normalize(in io.Reader, out io.Writer) error {
	r := bufio.NewReader(in)
	for {
		line, err := r.ReadString('\n')
		if len(line) > 0 {
			if !strings.HasPrefix(line, "Clojure ") && !strings.HasPrefix(line, "Full report at:") {
				loc := prompt.FindStringIndex(line)
				if loc != nil {
					rest := line[loc[1]:]
					if strings.TrimSpace(rest) == "" {
						line = ""
					} else {
						line = rest
					}
				}
				if line != "" {
					if _, writeErr := io.WriteString(out, line); writeErr != nil {
						return writeErr
					}
				}
			}
		}
		if err != nil {
			if err == io.EOF {
				return nil
			}
			return err
		}
	}
}
