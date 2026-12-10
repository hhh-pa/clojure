// Command setup-instrumentation provisions Intel Pin and builds the
// vendored instruction-counting pintool.
package main

import (
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"
)

const (
	defaultPinURL    = "https://software.intel.com/sites/landingpage/pintool/downloads/pin-external-4.4-99977-g54fbb8814-gcc-linux.tar.gz"
	defaultPinSHA256 = "3138183a5d2b51ea5c8f29edd148b67ac9c249e2c510cc0e9e2a5880f523a34c"
	pinTopDir        = "pin-external-4.4-99977-g54fbb8814-gcc-linux"
)

func main() {
	if len(os.Args) != 1 {
		fmt.Fprintln(os.Stderr, "usage: setup-instrumentation")
		os.Exit(2)
	}
	if err := setup(); err != nil {
		fmt.Fprintln(os.Stderr, "setup-instrumentation:", err)
		os.Exit(1)
	}
}

func setup() error {
	root, err := findRoot(".")
	if err != nil {
		return err
	}
	instrumentDir := os.Getenv("INSTRUMENTATION_DIR")
	if instrumentDir == "" {
		home, err := os.UserHomeDir()
		if err != nil {
			return err
		}
		instrumentDir = filepath.Join(home, "instrumentation")
	}
	instrumentDir, err = filepath.Abs(instrumentDir)
	if err != nil {
		return err
	}
	kitDir := filepath.Join(instrumentDir, pinTopDir)
	bin := filepath.Join(kitDir, "pin")
	toolBuild := filepath.Join(instrumentDir, "toolbuild")
	tool := filepath.Join(toolBuild, "obj-intel64", "inscount.so")
	if !executable(bin) || !regularFile(tool) {
		if _, err := exec.LookPath("g++"); err != nil {
			return fmt.Errorf("g++ is required to build the inscount tool")
		}
		if _, err := exec.LookPath("make"); err != nil {
			return fmt.Errorf("make is required to build the inscount tool")
		}
		src := filepath.Join(root, "scripts", "ci", "instrumentation")
		for _, name := range []string{"inscount.cpp", "makefile", "makefile.rules"} {
			if !regularFile(filepath.Join(src, name)) {
				return fmt.Errorf("tool sources missing at %s", src)
			}
		}
		if err := os.MkdirAll(instrumentDir, 0o755); err != nil {
			return err
		}
		if !executable(bin) {
			fmt.Fprintln(os.Stderr, "setup-instrumentation: downloading Pin 4.4 kit...")
			archive := filepath.Join(instrumentDir, "pin-kit.tar.gz")
			url := envOr("PIN_URL", defaultPinURL)
			if err := downloadFile(url, archive); err != nil {
				return err
			}
			want := strings.ToLower(envOr("PIN_SHA256", defaultPinSHA256))
			sum, err := fileSHA256(archive)
			if err != nil {
				return err
			}
			if sum != want {
				return fmt.Errorf("kit checksum mismatch: got %s, want %s", sum, want)
			}
			if err := run(os.Stdout, os.Stderr, "tar", "xzf", archive, "-C", instrumentDir); err != nil {
				return fmt.Errorf("extract Pin kit: %w", err)
			}
			if err := os.Remove(archive); err != nil {
				return err
			}
		}
		fmt.Fprintln(os.Stderr, "setup-instrumentation: building inscount tool...")
		if err := os.RemoveAll(toolBuild); err != nil {
			return err
		}
		if err := os.MkdirAll(toolBuild, 0o755); err != nil {
			return err
		}
		for _, name := range []string{"inscount.cpp", "makefile", "makefile.rules"} {
			if err := copy(filepath.Join(src, name), filepath.Join(toolBuild, name)); err != nil {
				return err
			}
		}
		buildLog := filepath.Join(os.TempDir(), "instrumentation-tool-build.log")
		log, err := os.Create(buildLog)
		if err != nil {
			return err
		}
		cmd := exec.Command("make", "-C", toolBuild, "PIN_ROOT="+kitDir)
		cmd.Stdout, cmd.Stderr = log, log
		buildErr := cmd.Run()
		log.Close()
		if buildErr != nil {
			return fmt.Errorf("tool build failed: %w\n%s", buildErr, tail(buildLog, 20))
		}
	}
	if !executable(bin) {
		return fmt.Errorf("pin launcher missing at %s", bin)
	}
	if !regularFile(tool) {
		return fmt.Errorf("tool missing at %s", tool)
	}
	if err := run(io.Discard, io.Discard, bin, "-version"); err != nil {
		return fmt.Errorf("pin launcher does not run: %w", err)
	}
	fmt.Printf("INSTRUMENTATION_BIN=%s\n", bin)
	fmt.Printf("INSTRUMENTATION_TOOL=%s\n", tool)
	if githubEnv := os.Getenv("GITHUB_ENV"); githubEnv != "" {
		f, err := os.OpenFile(githubEnv, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o600)
		if err != nil {
			return err
		}
		_, err = fmt.Fprintf(f, "INSTRUMENTATION_BIN=%s\nINSTRUMENTATION_TOOL=%s\n", bin, tool)
		closeErr := f.Close()
		if err != nil {
			return err
		}
		if closeErr != nil {
			return closeErr
		}
	}
	return nil
}

func downloadFile(url, path string) error {
	client := &http.Client{Timeout: 10 * time.Minute}
	var lastErr error
	for attempt := 0; attempt < 4; attempt++ {
		resp, err := client.Get(url)
		if err == nil {
			if resp.StatusCode != http.StatusOK {
				lastErr = fmt.Errorf("HTTP %s", resp.Status)
				resp.Body.Close()
			} else {
				f, createErr := os.Create(path)
				if createErr != nil {
					resp.Body.Close()
					return createErr
				}
				_, copyErr := io.Copy(f, resp.Body)
				bodyCloseErr := resp.Body.Close()
				fileCloseErr := f.Close()
				if copyErr == nil && bodyCloseErr == nil && fileCloseErr == nil {
					return nil
				}
				_ = os.Remove(path)
				lastErr = errors.Join(copyErr, bodyCloseErr, fileCloseErr)
			}
		} else {
			lastErr = err
		}
		if attempt < 3 {
			time.Sleep(time.Duration(attempt+1) * time.Second)
		}
	}
	return fmt.Errorf("download Pin kit after 4 attempts: %w", lastErr)
}

func fileSHA256(path string) (string, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer f.Close()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return "", err
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

func copy(src, dst string) error {
	in, err := os.Open(src)
	if err != nil {
		return err
	}
	defer in.Close()
	out, err := os.OpenFile(dst, os.O_CREATE|os.O_TRUNC|os.O_WRONLY, 0o644)
	if err != nil {
		return err
	}
	_, copyErr := io.Copy(out, in)
	closeErr := out.Close()
	if copyErr != nil {
		return copyErr
	}
	return closeErr
}

func run(stdout, stderr io.Writer, name string, args ...string) error {
	cmd := exec.Command(name, args...)
	cmd.Stdout, cmd.Stderr = stdout, stderr
	return cmd.Run()
}

func tail(path string, n int) string {
	data, err := os.ReadFile(path)
	if err != nil {
		return ""
	}
	lines := strings.Split(strings.TrimRight(string(data), "\n"), "\n")
	if len(lines) > n {
		lines = lines[len(lines)-n:]
	}
	return strings.Join(lines, "\n")
}

func envOr(key, fallback string) string {
	if value := os.Getenv(key); value != "" {
		return value
	}
	return fallback
}

func executable(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.Mode().IsRegular() && info.Mode()&0o111 != 0
}

func regularFile(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.Mode().IsRegular()
}

func findRoot(start string) (string, error) {
	dir, err := filepath.Abs(start)
	if err != nil {
		return "", err
	}
	for {
		if regularFile(filepath.Join(dir, "scripts", "ci", "instrumentation", "inscount.cpp")) &&
			regularFile(filepath.Join(dir, "scripts", "ci", "go", "go.mod")) {
			return dir, nil
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			return "", fmt.Errorf("cannot find repository root from %s", start)
		}
		dir = parent
	}
}
