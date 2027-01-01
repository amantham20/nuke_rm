# Contributing to nuke

Thank you for considering contributing to nuke! This document provides guidelines for contributing to the project.

## Getting Started

1. Fork the repository
2. Clone your fork: `git clone https://github.com/YOUR_USERNAME/nuke_rm.git`
3. Create a new branch: `git checkout -b feature/your-feature-name`
4. Make your changes
5. Run tests: `make lint test integration-test`
6. Commit your changes: `git commit -m "Add your feature"`
7. Push to your fork: `git push origin feature/your-feature-name`
8. Create a Pull Request

## Development Setup

### Prerequisites

- [Rust](https://rustup.rs) 1.89 or later, with clippy and rustfmt
- Make (optional but recommended)

### Building

```bash
# Build a debug binary, or an optimized one
make build
make build-prod

# Run the unit tests and the end-to-end tests
make test
make integration-test

# Check formatting and run clippy
make lint
```

`make help` lists all targets. They are thin wrappers around `cargo`, which works just as well.

`nuke` deletes things for real: when you try a build out, set `HOME` to a temporary directory and work in there.

## Code Style

- Run `make fmt` and `make lint` before committing
- Use meaningful variable and function names
- Comments explain why, not what
- When in doubt, delete less, and report errors instead of ignoring them

## Testing

- Write tests for new features
- Ensure existing tests pass before submitting PR
- Aim for good test coverage
- Never touch the real home directory in a test

## Pull Request Guidelines

1. **Title**: Use a clear, descriptive title
2. **Description**: Explain what changes you made and why
3. **Tests**: Include tests for new features
4. **Documentation**: Update README if needed
5. **Single Purpose**: Keep PRs focused on one thing

## Releasing

1. Set `version` in `Cargo.toml`, run `cargo build` to update `Cargo.lock`, and merge that to `main`
2. Tag it and push the tag: `git tag v2.0.0 && git push origin v2.0.0`

The release workflow checks that the tag matches, runs the whole CI, and publishes the binaries with `checksums.txt`. The [Homebrew tap](https://github.com/amantham20/homebrew-tap) picks the release up within a day; to speed that up, run its "Update nuke" workflow by hand.

## Reporting Issues

When reporting issues, please include:

- OS and version
- `nuke --version`
- Steps to reproduce
- Expected vs actual behavior
- Any error messages

## Feature Requests

Feature requests are welcome! Please:

1. Check if the feature already exists or is planned
2. Provide a clear use case
3. Be open to discussion about implementation

## Code of Conduct

- Be respectful and inclusive
- Welcome newcomers
- Focus on constructive feedback
- No harassment or discrimination

## License

By contributing, you agree that your contributions will be licensed under the MIT License.
