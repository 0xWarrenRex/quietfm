# Privacy & Build Sanitization Standard

This document defines the sanitization standard applied to source code, Git history, build pipelines, and compiled release binaries in this repository.

## 1. Source Code & Configuration

- **No local absolute paths**: Never hardcode developer machine paths (e.g., `C:\Users\...`, `/Users/...`, `/home/...`, or custom drive paths) in source code, scripts, or documentation.
- **No local mirror or credential files**: Local Cargo mirror configs (`.cargo/config.toml`), `.env` files, build outputs (`/target`, `/dist`), and IDE directories must remain listed in `.gitignore`.
- **No personal identifiers**: Avoid embedding personal usernames, real emails, hostnames, or local tooling metadata in comments, docs, or commit messages.

## 2. Git History Hygiene

- Use bilingual Chinese + English commit subjects and bodies.
- Use a privacy-preserving Git email (`0xWarrenRex@users.noreply.github.com`) for public commits.
- Run the sanitization check script before pushing or tagging a release.

## 3. Compiled Binary Sanitization (Rust)

Every release build applies:

1. **Cargo release profile (`Cargo.toml`)**: `strip = true`, `lto = true`, `codegen-units = 1`, `panic = "abort"`.
2. **Compiler path remapping (`RUSTFLAGS`)**:
   - **Windows (PowerShell)**:
     ```powershell
     $env:RUSTFLAGS = "--remap-path-prefix=$env:USERPROFILE=/build --remap-path-prefix=$PWD=/src"
     ```
   - **macOS / Linux (Bash)**:
     ```bash
     RUSTFLAGS="--remap-path-prefix=$HOME=/build --remap-path-prefix=$PWD=/src"
     ```

## 4. Automated Verification

- **Windows**: `powershell -ExecutionPolicy Bypass -File .\scripts\sanitize-check.ps1`
- **macOS / Linux**: `./scripts/sanitize-check.sh`
