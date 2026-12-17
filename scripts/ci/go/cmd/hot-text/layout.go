package main

import (
	"bufio"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"unicode"
)

const tokenChars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_*!?<>=+-/.'"

func isTokenChar(r rune) bool {
	return r < 128 && strings.ContainsRune(tokenChars, r)
}

// sourceTokens returns the head symbols following each opening list
// delimiter, matching the scanner used by clj-aot's layout parser.
func sourceTokens(source string) []string {
	runes := []rune(source)
	seen := map[string]bool{}
	var ordered []string
	add := func(token string) {
		if token != "" && !seen[token] {
			seen[token] = true
			ordered = append(ordered, token)
		}
	}
	// tokenState: -1 is no token, 0 is immediately after `(`,
	// and 1 is accumulating a token.
	tokenState := -1
	var token strings.Builder
	inString := false
	for i := 0; i < len(runes); i++ {
		c := runes[i]
		if !inString && tokenState == 1 && !isTokenChar(c) {
			add(token.String())
			token.Reset()
			tokenState = -1
		}
		if inString {
			if c == '\\' && i+1 < len(runes) {
				i++
			} else if c == '"' {
				inString = false
			}
		} else {
			switch {
			case c == '"':
				token.Reset()
				tokenState = -1
				inString = true
			case c == ';':
				for i < len(runes) && runes[i] != '\n' {
					i++
				}
				i--
			case c == '\\':
				if tokenState == 0 {
					tokenState = -1
				}
				i++
			case c == '(':
				token.Reset()
				tokenState = 0
			case tokenState == 0:
				if !unicode.IsSpace(c) {
					if isTokenChar(c) {
						token.WriteRune(c)
						tokenState = 1
					} else {
						tokenState = -1
					}
				}
			case tokenState == 1:
				if isTokenChar(c) {
					token.WriteRune(c)
				} else {
					add(token.String())
					token.Reset()
					tokenState = -1
				}
			}
		}
	}
	if tokenState == 1 {
		add(token.String())
	}
	sort.Strings(ordered)
	return ordered
}

func executedAnyObject(path string) ([]string, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	scan := newCallgrindScanner(f)
	names, current := map[string]string{}, ""
	skip := false
	seen := map[string]bool{}
	var order []string
	for scan.Scan() {
		line := scan.Text()
		switch {
		case strings.HasPrefix(line, "fn="):
			current = resolveCallgrind(names, line[3:])
		case strings.HasPrefix(line, "cfn="):
			resolveCallgrind(names, line[4:])
		case strings.HasPrefix(line, "calls="):
			skip = true
		case isCallgrindCost(line):
			if skip {
				skip = false
			} else if current != "" && !seen[current] {
				seen[current] = true
				order = append(order, current)
			}
		}
	}
	if err := scan.Err(); err != nil {
		return nil, err
	}
	return order, nil
}

// newCallgrindScanner is split out so both profile readers use the same
// large-line limit as callgrind's generated output.
func newCallgrindScanner(r io.Reader) *bufio.Scanner {
	s := bufio.NewScanner(r)
	s.Buffer(make([]byte, 64*1024), 16*1024*1024)
	return s
}

func sizesFromBinary(binary string) (map[string]uint64, error) {
	out := map[string]uint64{}
	if binary == "" {
		return out, nil
	}
	cmd := exec.CommandContext(commandContext, "nm", "-S", "--defined-only", binary)
	data, err := cmd.Output()
	if err != nil {
		return nil, fmt.Errorf("nm -S --defined-only %s: %w", binary, err)
	}
	for _, line := range strings.Split(string(data), "\n") {
		fields := strings.Fields(line)
		if len(fields) != 4 || len(fields[2]) != 1 ||
			!strings.ContainsRune("tTwW", rune(fields[2][0])) || fields[1] == "0" {
			continue
		}
		n, err := strconv.ParseUint(fields[1], 16, 64)
		if err != nil {
			continue
		}
		out[globSymbol(fields[3])] += n
	}
	return out, nil
}

type layoutProgram struct {
	name   string
	tokens []string
	runs   []string
}

func layoutDB(args []string) error {
	fs := flag.NewFlagSet("layout-db", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	sizesBinary := fs.String("sizes", "", "symbols-kept binary linked against the profiled runtime")
	if err := fs.Parse(args); err != nil {
		return err
	}
	rest := fs.Args()
	if len(rest) < 2 {
		return fmt.Errorf("usage: hot-text layout-db [--sizes BINARY] OUT.dat SOURCE.clj=PROFILE.cg...")
	}
	outPath, pairs := rest[0], rest[1:]
	bytesByGlob, err := sizesFromBinary(*sizesBinary)
	if err != nil {
		return err
	}
	globSet := map[string]bool{}
	var programs []layoutProgram
	for _, pair := range pairs {
		src, profile, ok := strings.Cut(pair, "=")
		if !ok {
			return fmt.Errorf("invalid source/profile pair %q (want SOURCE=PROFILE)", pair)
		}
		if _, err := os.Stat(profile); err != nil {
			if os.IsNotExist(err) {
				continue
			}
			return err
		}
		names, err := executedAnyObject(profile)
		if err != nil {
			return fmt.Errorf("read profile %s: %w", profile, err)
		}
		var runs []string
		seen := map[string]bool{}
		for _, name := range names {
			if !symbolName.MatchString(name) || strings.HasPrefix(name, "0x") {
				continue
			}
			g := globSymbol(name)
			if !seen[g] {
				seen[g] = true
				runs = append(runs, g)
				globSet[g] = true
			}
		}
		sort.Strings(runs)
		source, err := os.ReadFile(src)
		if err != nil {
			return err
		}
		programs = append(programs, layoutProgram{
			name:   strings.TrimSuffix(filepath.Base(src), ".clj"),
			tokens: sourceTokens(strings.ToValidUTF8(string(source), "\uFFFD")),
			runs:   runs,
		})
	}
	globs := make([]string, 0, len(globSet))
	for glob := range globSet {
		globs = append(globs, glob)
	}
	sort.Strings(globs)
	index := make(map[string]int, len(globs))
	for i, glob := range globs {
		index[glob] = i
	}
	var b strings.Builder
	fmt.Fprintf(&b, "/* Generated by hot-text layout-db: %d functions from %d generic training programs. Do not edit. */\n",
		len(globs), len(programs))
	for _, g := range globs {
		fmt.Fprintf(&b, "G %s %d\n", g, bytesByGlob[g])
	}
	for _, p := range programs {
		fmt.Fprintf(&b, "P %s\nT %s\nF ", p.name, strings.Join(p.tokens, " "))
		for i, glob := range p.runs {
			if i != 0 {
				b.WriteByte(' ')
			}
			fmt.Fprint(&b, index[glob])
		}
		b.WriteByte('\n')
	}
	if err := os.WriteFile(outPath, []byte(b.String()), 0o644); err != nil {
		return err
	}
	fmt.Printf("%d functions, %d training programs -> %s\n", len(globs), len(programs), outPath)
	return nil
}
