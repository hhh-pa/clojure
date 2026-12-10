// Command hot-text profiles the runtime's generic training programs and
// generates the interpreter/AOT linker orders and AOT layout table.
package main

import (
	"context"
	"fmt"
	"os"
	"os/signal"
	"path/filepath"
	"syscall"
)

var commandContext = context.Background()

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	commandContext = ctx
	if err := run(os.Args[1:]); err != nil {
		fmt.Fprintln(os.Stderr, "hot-text:", err)
		os.Exit(1)
	}
}

func run(args []string) error {
	if len(args) == 0 {
		return fmt.Errorf("usage: hot-text {run|regen-run|regen-aot|profile-order|layout-db|merge-run} [args]")
	}
	switch args[0] {
	case "profile-order":
		return profileOrder(args[1:])
	case "layout-db":
		return layoutDB(args[1:])
	case "merge-run":
		return mergeRunLayout(args[1:])
	case "regen-run":
		return regenRun(args[1:])
	case "regen-aot":
		return regenAOT(args[1:])
	case "run":
		return runHotText(args[1:])
	default:
		return fmt.Errorf("unknown subcommand %q", args[0])
	}
}

func findRepoRoot(start string) (string, error) {
	dir, err := filepath.Abs(start)
	if err != nil {
		return "", err
	}
	for {
		if isDir(filepath.Join(dir, "scripts", "bench", "hot-text")) &&
			isDir(filepath.Join(dir, "rust")) {
			return dir, nil
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			return "", fmt.Errorf("cannot find repository root from %s", start)
		}
		dir = parent
	}
}

func runHotText(args []string) error {
	root, err := findRepoRoot(".")
	if err != nil {
		return err
	}
	aot := false
	var out string
	for _, arg := range args {
		if arg == "--aot" {
			if aot {
				return fmt.Errorf("--aot specified more than once")
			}
			aot = true
			continue
		}
		if out != "" {
			return fmt.Errorf("usage: hot-text run [--aot] [OUT.ld]")
		}
		out = arg
	}
	if out != "" && !filepath.IsAbs(out) {
		out = filepath.Join(root, out)
	}
	if aot {
		if out == "" {
			out = filepath.Join(root, "rust", "hot-text-aot.ld")
		}
		return regenAOT([]string{filepath.Join(root, "rust"), out})
	}
	if out == "" {
		out = filepath.Join(root, "rust", "hot-text.ld")
	}
	return regenRun([]string{filepath.Join(root, "rust"), out})
}

func isDir(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.IsDir()
}
