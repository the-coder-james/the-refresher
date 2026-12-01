# ios-app-auto-refresher — `make` or `make help` lists everything.
#
# rustup's toolchain goes first on PATH: a Homebrew rustc (1.85) earlier on
# PATH is too old for this workspace (needs 1.89+).

SHELL := /bin/zsh
export PATH := $(HOME)/.cargo/bin:$(PATH)
# Full path on purpose: make runs simple recipe lines without a shell and
# looks commands up on its *original* PATH, which would find Homebrew's cargo.
CARGO := $(HOME)/.cargo/bin/cargo

REFRESH  := ./scripts/refresh.sh
# Held by whichever refresh is building/installing an app (CLI, app or background job).
LOCK     := $(HOME)/Library/Application Support/com.theprojects.ios-app-auto-refresher/refresh.lock
SCAN     ?= $(HOME)/Develop
EVERY    ?= 30m
APP_NAME := iOS App Refresher

.DEFAULT_GOAL := help
.PHONY: help refresh refresh-force dry-run status doctor devices list \
        add remove enable disable config login logout \
        schedule unschedule schedule-status \
        build gui gui-build gui-install win-build test lint fmt clean no-refresh-running autostart

help: ## Show this help
	@awk 'BEGIN {FS = ":.*## "} /^## / {printf "\n\033[1m%s\033[0m\n", substr($$0, 4)} /^[a-zA-Z_-]+:.*## / {printf "  \033[36m%-16s\033[0m %s\n", $$1, $$2}' $(MAKEFILE_LIST)
	@echo
	@echo "  Variables: APP=<name> (refresh one app)  DIR=<path> NAME=<name> (add)  SCAN=<folder>  EVERY=30m | AT=HH:MM (schedule)"

## Daily use

refresh: ## Rebuild/re-sign + install every app that needs it (APP=name for one)
	@$(REFRESH) $(APP)

refresh-force: ## Full rebuild + install even if nothing changed (APP=name for one)
	@$(REFRESH) $(APP) --force

dry-run: ## Show what a refresh would do, with the exact build scripts
	@$(REFRESH) $(APP) --dry-run

status: ## Days left before each app expires
	@$(REFRESH) status --check-device

doctor: ## Check Xcode, signing, the phone and each app's tools
	@$(REFRESH) doctor

devices: ## Phones this computer can see
	@$(REFRESH) devices

list: ## Registered apps and how each is built
	@$(REFRESH) list

## Projects

add: ## Add a project: `make add DIR=~/Develop/app [NAME=x]`, or just `make add` to pick from $(SCAN)
	@if [[ -n "$(DIR)" ]]; then \
		$(REFRESH) add "$(DIR)" $(if $(NAME),--name "$(NAME)"); \
	else \
		$(REFRESH) add --scan "$(SCAN)"; \
	fi

remove: ## Unregister an app (NAME=...); the app on the phone is untouched
	@[[ -n "$(NAME)" ]] || { echo "usage: make remove NAME=<app>"; exit 2; }
	@$(REFRESH) remove "$(NAME)"

enable: ## Include an app in refreshes again (NAME=...)
	@[[ -n "$(NAME)" ]] || { echo "usage: make enable NAME=<app>"; exit 2; }
	@$(REFRESH) enable "$(NAME)"

disable: ## Skip an app in refreshes without removing it (NAME=...)
	@[[ -n "$(NAME)" ]] || { echo "usage: make disable NAME=<app>"; exit 2; }
	@$(REFRESH) disable "$(NAME)"

config: ## Print the config file
	@$(REFRESH) config path && echo && $(REFRESH) config show

login: ## Apple ID for .ipa apps (Windows/Linux path); answers 2FA once
	@$(REFRESH) login

logout: ## Forget the saved Apple ID password
	@$(REFRESH) logout

## Background refresh

autostart: ## Start the menu bar app at login (+ background refresh); AUTOSTART=off to undo
	@$(REFRESH) autostart $(or $(AUTOSTART),on)

schedule: ## Background refresh: check every EVERY (30m) and refresh apps near expiry over USB/Wi-Fi; AT=HH:MM for once a day
	@if [[ -n "$(AT)" ]]; then $(REFRESH) schedule install --at "$(AT)"; else $(REFRESH) schedule install --every "$(EVERY)"; fi

unschedule: ## Remove the background job
	@$(REFRESH) schedule uninstall

schedule-status: ## Is the background job installed? (+ last runs)
	@$(REFRESH) schedule status
	@L="$$HOME/Library/Application Support/com.theprojects.ios-app-auto-refresher/logs"; \
	 [[ -s "$$L/scheduled.out.log" ]] && { echo; echo "recent background runs:"; tail -n 12 "$$L/scheduled.out.log"; } || true; \
	 [[ -s "$$L/scheduled.err.log" ]] && { echo; echo "recent errors:"; tail -n 5 "$$L/scheduled.err.log"; } || true

## Build

# One build at a time: compiling Rust while an app's Xcode build runs slows both
# down badly, so compile targets wait for the running refresh instead.
no-refresh-running:
	@if [[ -f "$(LOCK)" ]] && kill -0 "$$(cat "$(LOCK)")" 2>/dev/null; then \
		echo "error: an app refresh is running (pid $$(cat "$(LOCK)")) - builds run one at a time."; \
		echo "       wait for it to finish (make schedule-status, or the app's status card), then retry."; \
		exit 1; \
	fi


build: no-refresh-running ## Build the refresher CLI (release)
	$(CARGO) build --release -p refresher

gui: no-refresh-running ## Run the desktop app (dev build)
	$(CARGO) run -p refresher-app

gui-build: no-refresh-running ## Bundle "iOS App Refresher.app" → target/release/bundle/
	@./scripts/bundle-macos.sh

gui-install: no-refresh-running ## Bundle the desktop app and copy it to /Applications
	@./scripts/bundle-macos.sh --install

win-build: no-refresh-running ## Cross-build the Windows app from this Mac → dist/ (needs cargo-xwin)
	$(CARGO) xwin build --release --target x86_64-pc-windows-msvc -p refresher-app -p refresher
	@mkdir -p "dist/$(APP_NAME) (Windows)"
	@cp target/x86_64-pc-windows-msvc/release/ios-app-refresher.exe target/x86_64-pc-windows-msvc/release/refresher.exe "dist/$(APP_NAME) (Windows)/"
	@echo "✓ dist/$(APP_NAME) (Windows)/ios-app-refresher.exe"

test: no-refresh-running ## Unit tests
	$(CARGO) test --workspace

lint: no-refresh-running ## Formatting check + clippy, warnings as errors
	$(CARGO) fmt --all --check
	$(CARGO) clippy --workspace --all-targets -- -D warnings

fmt: ## Format the code (rustfmt.toml)
	$(CARGO) fmt --all

clean: ## Remove build output (not your config, logs or IPAs)
	$(CARGO) clean
