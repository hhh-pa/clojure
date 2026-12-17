# Repository guidance

- Before creating or expanding a script, consider whether its functionality should instead be implemented as Go code in `scripts/ci/go`. Prefer Go for reusable repository tooling where practical; if a script is more appropriate, keep it minimal and explain why Go is not a better fit.
- LLVM 23.1.5 is installed locally under `$HOME/.local/llvm-23`; source `$HOME/.local/llvmenv.sh` before LLVM/AOT builds (it sets `LLVM_SYS_231_PREFIX`, the LTO library, `LIBRARY_PATH`, and `PATH`). Check this toolchain before concluding LLVM is unavailable.
