# Makefile for nuke

CARGO      ?= cargo
PREFIX     ?= /usr/local
BINDIR     ?= $(PREFIX)/bin
TARGET_DIR  = $(or $(CARGO_TARGET_DIR),target)

.DEFAULT_GOAL := help
.PHONY: build build-prod test integration-test lint fmt install uninstall clean help

build: ## Build a debug binary (target/debug/nuke)
	$(CARGO) build --locked

build-prod: ## Build an optimized binary (target/release/nuke)
	$(CARGO) build --locked --release

test: ## Run the unit and end-to-end tests
	$(CARGO) test --locked

integration-test: ## Run the scenarios shared with nuke 1.x against a release build
	bash scripts/integration_test.sh

lint: ## Check formatting and run clippy
	$(CARGO) fmt --check
	$(CARGO) clippy --locked --all-targets -- -D warnings

fmt: ## Format the code
	$(CARGO) fmt

# Does not build, so that `sudo make install` never runs cargo as root.
install: ## Install what build-prod built to PREFIX/bin (default /usr/local/bin)
	@test -f "$(TARGET_DIR)/release/nuke" || { echo "Run 'make build-prod' first." >&2; exit 1; }
	install -d "$(DESTDIR)$(BINDIR)"
	install -m 755 "$(TARGET_DIR)/release/nuke" "$(DESTDIR)$(BINDIR)/nuke"

uninstall: ## Remove the installed binary
	rm -f "$(DESTDIR)$(BINDIR)/nuke"

clean: ## Remove build artifacts
	$(CARGO) clean

help: ## Show this help
	@echo "Usage: make <target> [PREFIX=/usr/local] [DESTDIR=]"
	@echo ""
	@awk -F ':.*## ' '/^[a-z-]+:.*## / { printf "  %-18s %s\n", $$1, $$2 }' Makefile
