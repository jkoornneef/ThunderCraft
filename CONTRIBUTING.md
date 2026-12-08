# Contributing to ThunderCraft

Thanks for your interest in ThunderCraft! This document explains how
to build, test, and submit changes.

## Getting started

The Rust application lives in [`app/`](app). You need Rust and Cargo —
see https://www.rust-lang.org/tools/install

On Windows, the convenience batch files at the repository root build
it for you:

```bat
build-debug.bat
build-release.bat
```

Or build manually:

```powershell
Set-Location app
cargo build
cargo run
```

## Running the tests

```powershell
Set-Location app
cargo test
```

Please run the tests before submitting a pull request, and add tests
for behavior you change or introduce — a few focused cases that would
fail without your change are ideal.

## Submitting changes

1. Open an issue first for anything larger than a small fix, so we
   can agree on the approach before you invest time.
2. Fork the repository and create a topic branch from `main`.
3. Make your change, keeping it focused — one concern per pull
   request, and no unrelated reformatting.
4. Run `cargo test` (and `cargo build` / `build-debug.bat`) to make
   sure everything still passes.
5. Open a pull request describing what changed and why.

## Style

- Follow the existing code style; `cargo fmt` formatting is welcome.
- Only comment code that needs a bit of clarification.
- Keep changes surgical: fix the issue at hand, don't refactor
  unrelated code in the same pull request.

## Reporting bugs

Open a GitHub issue with:

- What you did (exact commands or clicks)
- What you expected
- What happened instead
- Your Windows version and ThunderCraft version/build

For security vulnerabilities, please follow [SECURITY.md](SECURITY.md)
instead of opening a public issue.

## License

By contributing, you agree that your contributions will be licensed
under the [MIT License](LICENSE).
