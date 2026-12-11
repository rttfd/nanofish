# ==============================================================================
# Makefile for nanofish
# ==============================================================================
#
# This Makefile provides convenient commands for development, testing, and
# publishing nanofish. It uses the same commands as the GitHub Actions
# CI/CD workflows to ensure consistency between local development and CI.
#
# The Rust version is automatically extracted from Cargo.toml to ensure
# alignment with the project's rust-version requirement.
#
# rustfmt.toml uses unstable options and needs nightly, pinned by date here, in
# rustfmt.toml and in the CI workflow. Bump all three together.
RUSTFMT_TOOLCHAIN := nightly-2026-12-04
#
# Usage:
#   make help          - Show all available targets
#   make ci            - Run all CI checks (fmt-check, check, lint, test-all, doc-check)
#   make pre-commit    - Run pre-commit checks (fmt, lint, test-all)
#   make publish       - Publish to crates.io
#
# ==============================================================================

.PHONY: help
help: ## Show this help message
	@echo "Available targets:"
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | sort | awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-20s\033[0m %s\n", $$1, $$2}'

# Rust version - automatically extracted from Cargo.toml
RUST_VERSION := $(shell grep 'rust-version = ' Cargo.toml | head -1 | sed 's/.*rust-version = "\(.*\)"/\1/')

FEATURES ?=

.PHONY: install-hooks
install-hooks: ## Install git hooks (prevents direct push to main)
	git config core.hooksPath .githooks
	@echo "Git hooks installed from .githooks/"

.PHONY: install-rust
install-rust: ## Install Rust toolchain with required components
	rustup toolchain install $(RUST_VERSION)
	rustup component add rustfmt clippy --toolchain $(RUST_VERSION)

.PHONY: fmt
fmt: ## Format all code (pinned nightly)
	cargo +$(RUSTFMT_TOOLCHAIN) fmt --all

.PHONY: fmt-check
fmt-check: ## Check code formatting
	cargo +$(RUSTFMT_TOOLCHAIN) fmt --all --check

.PHONY: check
check: ## Type-check all targets on all feature combinations
	@for features in "" "embassy" "smoltcp" "tls" "embassy,tls" "smoltcp,tls" "embassy,smoltcp,tls,log" "embassy,tls,defmt"; do \
		echo "Checking with features: $$features"; \
		cargo +$(RUST_VERSION) check --all-targets --features "$$features" || exit 1; \
	done

.PHONY: lint
lint: clippy-all ## Run clippy (pedantic; no unwrap, expect, or panic outside tests) on all feature combinations

.PHONY: clippy
clippy: ## Run clippy lints
ifeq ($(FEATURES),)
	cargo +$(RUST_VERSION) clippy --all-targets -- -D warnings -W clippy::pedantic
else
	cargo +$(RUST_VERSION) clippy --all-targets --features "$(FEATURES)" -- -D warnings -W clippy::pedantic
endif

.PHONY: clippy-all
clippy-all: ## Run clippy on all feature combinations
	@echo "Running clippy with no default features"; \
	cargo +$(RUST_VERSION) clippy --all-targets --no-default-features -- -D warnings -W clippy::pedantic
	@echo "Running clippy with no default features and tls"; \
	cargo +$(RUST_VERSION) clippy --all-targets --no-default-features --features "tls" -- -D warnings -W clippy::pedantic
	@echo "Running clippy with no default features and smoltcp"; \
	cargo +$(RUST_VERSION) clippy --all-targets --no-default-features --features "smoltcp" -- -D warnings -W clippy::pedantic
	@for features in "" "embassy" "smoltcp" "tls" "embassy,tls" "smoltcp,tls" "log" "embassy,log" "defmt" "embassy,defmt" "tls,log" "embassy,tls,log" "tls,defmt" "embassy,tls,defmt"; do \
		echo "Running clippy with features: $$features"; \
		cargo +$(RUST_VERSION) clippy --all-targets --features "$$features" -- -D warnings -W clippy::pedantic || exit 1; \
	done

.PHONY: test
test: ## Run tests
ifeq ($(FEATURES),)
	cargo +$(RUST_VERSION) test
else
	cargo +$(RUST_VERSION) test --features "$(FEATURES)"
endif

.PHONY: test-all
test-all: ## Run tests on all feature combinations
	@echo "Running tests with no default features"; \
	cargo +$(RUST_VERSION) test --no-default-features
	@echo "Running tests with no default features and tls"; \
	cargo +$(RUST_VERSION) test --no-default-features --features "tls"
	@echo "Running tests with no default features and smoltcp"; \
	cargo +$(RUST_VERSION) test --no-default-features --features "smoltcp"
	@for features in "" "embassy" "smoltcp" "tls" "embassy,tls" "smoltcp,tls" "log" "embassy,log" "defmt" "embassy,defmt" "tls,log" "embassy,tls,log" "tls,defmt" "embassy,tls,defmt"; do \
		echo "Running tests with features: $$features"; \
		cargo +$(RUST_VERSION) test --features "$$features" || exit 1; \
	done

BASELINE ?= main
BENCH ?=

.PHONY: bench
bench: ## Run the benchmarks (BENCH=regex runs a subset)
	cargo +$(RUST_VERSION) bench --bench http -- "$(BENCH)"

.PHONY: bench-save
bench-save: ## Save the benchmarks as BASELINE (default main)
	cargo +$(RUST_VERSION) bench --bench http -- --save-baseline "$(BASELINE)" "$(BENCH)"

.PHONY: bench-compare
bench-compare: ## Compare the benchmarks with BASELINE (default main)
	cargo +$(RUST_VERSION) bench --bench http -- --baseline "$(BASELINE)" "$(BENCH)"

.PHONY: build
build: ## Build the crate
	cargo +$(RUST_VERSION) build

.PHONY: build-release
build-release: ## Build in release mode
	cargo +$(RUST_VERSION) build --release

.PHONY: doc
doc: ## Generate documentation
	cargo +$(RUST_VERSION) doc --no-deps

.PHONY: doc-check
doc-check: ## Check documentation builds without warnings on all feature combinations
	@for features in "" "embassy" "smoltcp" "tls" "embassy,tls" "smoltcp,tls" "embassy,smoltcp,tls,log" "embassy,tls,defmt"; do \
		echo "Checking docs with features: $$features"; \
		RUSTDOCFLAGS="-D warnings" cargo +$(RUST_VERSION) doc --no-deps --features "$$features" || exit 1; \
	done

.PHONY: doc-open
doc-open: ## Generate and open documentation
	cargo +$(RUST_VERSION) doc --no-deps --open

.PHONY: clean
clean: ## Clean build artifacts
	cargo clean

.PHONY: ci
ci: fmt-check check lint test-all doc-check ## Run all CI checks

.PHONY: pre-commit
pre-commit: fmt lint test-all ## Run pre-commit checks

.PHONY: verify-version
verify-version: ## Verify version configuration
	@echo "Checking crate configuration..."
	@VERSION=$$(grep '^version = ' Cargo.toml | head -1 | sed 's/version = "\(.*\)"/\1/'); \
	echo "  Version: $$VERSION"; \
	EDITION=$$(grep '^edition = ' Cargo.toml | head -1 | sed 's/edition = "\(.*\)"/\1/'); \
	echo "  Edition: $$EDITION"; \
	RUST_VER=$$(grep '^rust-version = ' Cargo.toml | head -1 | sed 's/rust-version = "\(.*\)"/\1/'); \
	echo "  Rust version: $$RUST_VER"

.PHONY: publish-dry-run
publish-dry-run: ## Dry run of publishing to crates.io
	cargo +$(RUST_VERSION) publish --dry-run

.PHONY: publish
publish: ## Publish to crates.io (needs a crates.io token; CI's comes from Trusted Publishing)
	cargo +$(RUST_VERSION) publish

.PHONY: release
release: ## Create and push a git tag for the current version
	@VERSION=$$(grep '^version = ' Cargo.toml | head -1 | sed 's/version = "\(.*\)"/\1/'); \
	echo "Creating tag v$$VERSION..."; \
	git tag "v$$VERSION"; \
	git push origin "v$$VERSION"

.PHONY: update-deps
update-deps: ## Update dependencies
	cargo update

.PHONY: all
all: ci doc ## Run all checks and build documentation