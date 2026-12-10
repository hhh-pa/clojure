// Command perf-207 runs the four recipes workloads used by the #207
// benchmark, checking each output against its shared test resource.
package main

import (
	"bytes"
	"context"
	"encoding/hex"
	"flag"
	"fmt"
	"io"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"sort"
	"strconv"
	"strings"
	"time"
	"unicode"
)

type benchmarkCase struct {
	script   string
	resource string
	label    string
}

var cases = []benchmarkCase{
	{"sort/bubble_sort/solution.clj", "sort/bubble_sort/solution", "sort"},
	{"string_related/suffix_array/string_function_calculation.clj", "string_related/suffix_array/string_function_calculation", "suffix-array"},
	{"data_structure/disjoint_set/connected_component.clj", "data_structure/disjoint_set/connected_component", "disjoint-set"},
	{"graph/shortest_path/dijkstrashortreach.clj", "graph/shortest_path/dijkstrashortreach", "dijkstra"},
}

func main() {
	binary := flag.String("binary", "", "clojure-rs binary")
	scripts := flag.String("scripts", "", "recipes source directory")
	resources := flag.String("resources", "", "shared resources directory")
	timeoutText := flag.String("timeout", "3600", "per-case timeout in seconds (or a Go duration)")
	var selected []string
	flag.Func("cases", "space- or comma-separated case labels", func(v string) error {
		selected = append(selected, strings.Split(v, ",")...)
		return nil
	})
	flag.Parse()
	// Match argparse's --cases LABEL... form as well as a comma-separated
	// value accepted by the Go flag package.
	args := flag.Args()
	for _, arg := range args {
		selected = append(selected, strings.Split(arg, ",")...)
	}
	if *binary == "" || *scripts == "" || *resources == "" {
		fmt.Fprintln(os.Stderr, "usage: perf-207 --binary BIN --scripts DIR --resources DIR [--timeout 3600] [--cases LABEL ...]")
		os.Exit(2)
	}
	timeout, err := parseTimeout(*timeoutText)
	if err != nil {
		fmt.Fprintln(os.Stderr, "perf-207:", err)
		os.Exit(2)
	}
	root, err := repoRoot(".")
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	*binary = rootedPath(root, *binary)
	*scripts = rootedPath(root, *scripts)
	*resources = rootedPath(root, *resources)
	if len(selected) == 0 {
		for _, c := range cases {
			selected = append(selected, c.label)
		}
	}
	if err := runBenchmarks(*binary, *scripts, *resources, timeout, selected, os.Stdout); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func parseTimeout(value string) (time.Duration, error) {
	if duration, err := time.ParseDuration(value); err == nil {
		return duration, nil
	}
	seconds, err := strconv.ParseFloat(value, 64)
	if err != nil || math.IsNaN(seconds) || math.IsInf(seconds, 0) {
		return 0, fmt.Errorf("invalid timeout %q (want seconds or a Go duration)", value)
	}
	maxSeconds := float64(time.Duration(1<<63-1)) / float64(time.Second)
	minSeconds := float64(time.Duration(-1<<63)) / float64(time.Second)
	if seconds >= maxSeconds || seconds <= minSeconds {
		return 0, fmt.Errorf("timeout is out of range: %q", value)
	}
	return time.Duration(seconds * float64(time.Second)), nil
}

func rootedPath(root, path string) string {
	if filepath.IsAbs(path) {
		return path
	}
	return filepath.Join(root, path)
}

func repoRoot(start string) (string, error) {
	dir, err := filepath.Abs(start)
	if err != nil {
		return "", err
	}
	for {
		if isDirectory(filepath.Join(dir, "rust")) &&
			isDirectory(filepath.Join(dir, "scripts", "bench", "hot-text")) &&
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

func isDirectory(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.IsDir()
}

func fileExists(path string) bool {
	_, err := os.Stat(path)
	return err == nil
}

func normalizeLines(data []byte) []string {
	text := strings.ToValidUTF8(string(data), "\uFFFD")
	var lines []string
	var current strings.Builder
	runes := []rune(text)
	for i := 0; i < len(runes); i++ {
		r := runes[i]
		if isLineBreak(r) {
			lines = append(lines, strings.TrimRightFunc(current.String(), unicode.IsSpace))
			current.Reset()
			if r == '\r' && i+1 < len(runes) && runes[i+1] == '\n' {
				i++
			}
		} else {
			current.WriteRune(r)
		}
	}
	if current.Len() > 0 {
		lines = append(lines, strings.TrimRightFunc(current.String(), unicode.IsSpace))
	}
	return lines
}

func isLineBreak(r rune) bool {
	switch r {
	case '\n', '\r', '\v', '\f', '\u001c', '\u001d', '\u001e', '\u0085', '\u2028', '\u2029':
		return true
	default:
		return false
	}
}

func runBenchmarks(binary, scripts, resources string, timeout time.Duration, selected []string, out io.Writer) error {
	selectedSet := map[string]bool{}
	for _, label := range selected {
		selectedSet[label] = true
	}
	failed := false
	for _, c := range cases {
		if !selectedSet[c.label] {
			continue
		}
		script := filepath.Join(scripts, filepath.FromSlash(c.script))
		resDir := filepath.Join(resources, filepath.FromSlash(c.resource))
		testCases, err := filepath.Glob(filepath.Join(resDir, "test_case_*"))
		if err != nil {
			return err
		}
		sort.Strings(testCases)
		fmt.Fprintf(out, "== %s: %s (%d cases)\n", c.label, c.script, len(testCases))
		for _, testCase := range testCases {
			ok, elapsed, message, err := runOne(binary, script, testCase, timeout)
			if err != nil {
				return err
			}
			fmt.Fprintf(out, "%s/%s %s %.2fs\n", c.label, filepath.Base(testCase), message, elapsed.Seconds())
			failed = failed || !ok
		}
	}
	if failed {
		return fmt.Errorf("one or more perf-207 cases failed")
	}
	return nil
}

func runOne(binary, script, testCase string, timeout time.Duration) (bool, time.Duration, string, error) {
	input, err := os.ReadFile(filepath.Join(testCase, "input.txt"))
	if err != nil {
		return false, 0, "", err
	}
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, binary, "run", script)
	cmd.Stdin = bytes.NewReader(input)
	var stdout, stderr bytes.Buffer
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	start := time.Now()
	err = cmd.Run()
	elapsed := time.Since(start)
	if ctx.Err() == context.DeadlineExceeded {
		return false, timeout, "TIMEOUT", nil
	}
	if err != nil {
		if exit, ok := err.(*exec.ExitError); ok {
			return false, elapsed, fmt.Sprintf("rc=%d %s", exit.ExitCode(), pythonBytesRepr(stderr.Bytes()[:min(200, stderr.Len())])), nil
		}
		return false, elapsed, "", err
	}
	expected, err := os.ReadFile(filepath.Join(testCase, "output.txt"))
	if err != nil {
		return false, elapsed, "", err
	}
	if !reflect.DeepEqual(normalizeLines(stdout.Bytes()), normalizeLines(expected)) {
		return false, elapsed, "OUTPUT-DIFF", nil
	}
	return true, elapsed, "OK", nil
}

func pythonBytesRepr(data []byte) string {
	quote := byte('\'')
	hasSingle, hasDouble := false, false
	for _, b := range data {
		hasSingle = hasSingle || b == '\''
		hasDouble = hasDouble || b == '"'
	}
	if hasSingle && !hasDouble {
		quote = '"'
	}
	var out strings.Builder
	out.WriteString("b")
	out.WriteByte(quote)
	for _, b := range data {
		switch b {
		case '\\', quote:
			out.WriteByte('\\')
			out.WriteByte(b)
		case '\t':
			out.WriteString(`\t`)
		case '\n':
			out.WriteString(`\n`)
		case '\r':
			out.WriteString(`\r`)
		default:
			if b >= 0x20 && b <= 0x7e {
				out.WriteByte(b)
			} else {
				out.WriteString(`\x`)
				var encoded [2]byte
				hex.Encode(encoded[:], []byte{b})
				out.Write(encoded[:])
			}
		}
	}
	out.WriteByte(quote)
	return out.String()
}
