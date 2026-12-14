package main

import (
	"bufio"
	"bytes"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
)

var callgrindID = regexp.MustCompile(`^\((\d+)\)\s*(.*)$`)
var symbolName = regexp.MustCompile(`^[A-Za-z0-9_.$]+$`)

func resolveCallgrind(table map[string]string, spec string) string {
	m := callgrindID.FindStringSubmatch(spec)
	if m == nil {
		return spec
	}
	if m[2] != "" {
		table[m[1]] = m[2]
	}
	if name, ok := table[m[1]]; ok {
		return name
	}
	return "?"
}

type functionProfile struct {
	names        []string
	instructions map[string]uint64
}

// executedFunctionProfile returns functions with self cost for the named
// object in first-appearance order, along with their instruction counts.
func executedFunctionProfile(path, base string) (functionProfile, error) {
	f, err := os.Open(path)
	if err != nil {
		return functionProfile{}, err
	}
	defer f.Close()
	scan := bufio.NewScanner(f)
	scan.Buffer(make([]byte, 64*1024), 16*1024*1024)
	objects, functions := map[string]string{}, map[string]string{}
	var object, function string
	skip := false
	seen := map[string]bool{}
	result := functionProfile{instructions: map[string]uint64{}}
	for scan.Scan() {
		line := strings.TrimSuffix(scan.Text(), "\r")
		switch {
		case strings.HasPrefix(line, "ob="):
			object = resolveCallgrind(objects, line[3:])
		case strings.HasPrefix(line, "cob="):
			resolveCallgrind(objects, line[4:])
		case strings.HasPrefix(line, "fn="):
			function = resolveCallgrind(functions, line[3:])
		case strings.HasPrefix(line, "cfn="):
			resolveCallgrind(functions, line[4:])
		case strings.HasPrefix(line, "calls="):
			skip = true
		case isCallgrindCost(line):
			if skip {
				skip = false
			} else if function != "" && object != "" && filepath.Base(object) == base {
				if !seen[function] {
					seen[function] = true
					result.names = append(result.names, function)
				}
				result.instructions[function] += callgrindInstructions(line)
			}
		}
	}
	if err := scan.Err(); err != nil {
		return functionProfile{}, err
	}
	return result, nil
}

func executedFunctions(path, base string) ([]string, error) {
	profile, err := executedFunctionProfile(path, base)
	return profile.names, err
}

// callgrindInstructions returns the first event count on a self-cost line.
// Callgrind's first event is Ir (instructions executed) for our profiles.
func callgrindInstructions(line string) uint64 {
	fields := strings.Fields(line)
	if len(fields) < 2 {
		return 0
	}
	count, err := strconv.ParseUint(strings.TrimPrefix(fields[1], "+"), 10, 64)
	if err != nil {
		return 0
	}
	return count
}

func isCallgrindCost(line string) bool {
	if line == "" {
		return false
	}
	c := line[0]
	return c >= '0' && c <= '9' || c == '+' || c == '-' || c == '*'
}

func archiveMembers(archive string) (map[string]string, error) {
	cmd := exec.CommandContext(commandContext, "nm", "-A", "--defined-only", archive)
	out, err := cmd.Output()
	if err != nil {
		// GNU nm can report an unreadable archive member with a nonzero
		// exit status after writing symbols for the members it could read.
		// Keep those results, as the previous Python implementation did.
		// Still report failures to start nm (or other non-exit errors).
		var exitErr *exec.ExitError
		if commandContext.Err() != nil || !errors.As(err, &exitErr) {
			return nil, fmt.Errorf("nm -A --defined-only %s: %w", archive, err)
		}
	}
	owner := map[string]string{}
	for _, line := range bytes.Split(out, []byte{'\n'}) {
		fields := strings.Fields(string(line))
		if len(fields) < 3 || !strings.ContainsRune("TtWi", rune(fields[len(fields)-2][0])) {
			continue
		}
		var member string
		for _, part := range strings.Split(fields[0], ":") {
			if strings.HasSuffix(part, ".o") || strings.HasSuffix(part, ".os") {
				member = part
			}
		}
		if member != "" {
			if _, exists := owner[fields[len(fields)-1]]; !exists {
				owner[fields[len(fields)-1]] = member
			}
		}
	}
	return owner, nil
}

func memberLines(archives, names []string) ([]string, error) {
	type ownerSet struct {
		lib   string
		owner map[string]string
	}
	owners := make([]ownerSet, 0, len(archives))
	for _, archive := range archives {
		owner, err := archiveMembers(archive)
		if err != nil {
			return nil, err
		}
		owners = append(owners, ownerSet{lib: filepath.Base(archive), owner: owner})
	}
	var lines []string
	done := map[string]bool{}
	for _, name := range names {
		for _, archive := range owners {
			member := archive.owner[name]
			key := archive.lib + ":" + member
			if member != "" && !done[key] {
				done[key] = true
				lines = append(lines, fmt.Sprintf("    *%s:%s(.text .text.*)\n", archive.lib, member))
				break
			}
		}
	}
	return lines, nil
}

func profileOrder(args []string) error {
	return profileOrderFrom(args, "profile-order")
}

func profileOrderFrom(args []string, generator string) error {
	const positionScale = uint64(1_000_000)
	var archives []string
	for len(args) > 0 && args[0] == "--archive" {
		if len(args) < 2 {
			return fmt.Errorf("--archive requires a path")
		}
		archives = append(archives, args[1])
		args = args[2:]
	}
	if len(args) < 3 {
		return fmt.Errorf("usage: hot-text profile-order [--archive LIB.a]... BINARY OUT.ld CALLGRIND_OUT...")
	}
	binary, out := args[0], args[1]
	profiles := args[2:]
	base := filepath.Base(binary)
	runs, instructions, positions := map[string]int{}, map[string]uint64{}, map[string]uint64{}
	for _, path := range profiles {
		profile, err := executedFunctionProfile(path, base)
		if err != nil {
			return fmt.Errorf("read profile %s: %w", path, err)
		}
		profileLength := uint64(len(profile.names))
		for position, name := range profile.names {
			runs[name]++
			positions[name] += uint64(position) * positionScale / profileLength
		}
		for name, count := range profile.instructions {
			instructions[name] += count
		}
	}
	names := make([]string, 0, len(runs))
	for name := range runs {
		names = append(names, name)
	}
	sort.Slice(names, func(i, j int) bool {
		if runs[names[i]] != runs[names[j]] {
			return runs[names[i]] > runs[names[j]]
		}
		if instructions[names[i]] != instructions[names[j]] {
			return instructions[names[i]] > instructions[names[j]]
		}
		// Earlier mean normalized first appearance across the generic
		// profiles is a locality signal when both hotness measures tie.
		if positions[names[i]] != positions[names[j]] {
			return positions[names[i]] < positions[names[j]]
		}
		// The symbol is the final tie-break for identical profile positions.
		return names[i] < names[j]
	})
	globs, seen := make([]string, 0, len(names)), map[string]bool{}
	for _, name := range names {
		if !symbolName.MatchString(name) || strings.HasPrefix(name, "0x") {
			continue
		}
		g := globSymbol(name)
		if !seen[g] {
			seen[g] = true
			globs = append(globs, g)
		}
	}
	members, err := memberLines(archives, names)
	if err != nil {
		return err
	}
	var b strings.Builder
	fmt.Fprintf(&b, "/* Generated by hot-text %s from %d workload\n", generator, len(profiles))
	b.WriteString("   profiles. Do not edit. */\n")
	b.WriteString("SECTIONS\n{\n  .text.hot :\n  {\n")
	for _, line := range members {
		b.WriteString(line)
	}
	for _, g := range globs {
		fmt.Fprintf(&b, "    *(.text*.%s)\n", g)
	}
	b.WriteString("  }\n}\nINSERT BEFORE .text;\n")
	if err := os.WriteFile(out, []byte(b.String()), 0o644); err != nil {
		return err
	}
	fmt.Printf("%d functions from %d profiles -> %d globs, %d archive members in %s\n",
		len(names), len(profiles), len(globs), len(members), out)
	return nil
}
