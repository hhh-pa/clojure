# Repository guidance

- Before creating or expanding a script, consider whether its functionality should instead be implemented as Go code in `scripts/ci/go`. Prefer Go for reusable repository tooling where practical; if a script is more appropriate, keep it minimal and explain why Go is not a better fit.
