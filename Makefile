REPO_OWNER=optionfactory
REPO_NAME=deadspool

SHELL=/bin/bash -o pipefail

build:
	@cargo build

build-release:
	@cargo build --release --target x86_64-unknown-linux-musl

test:
	@cargo test

run:
	@cargo run -- --dev

clean:
	-@rm -rf target/

# the dependencies with a newer version: first the ones Cargo.toml holds back, then the ones Cargo.lock does
check-updates:
	#cargo install cargo-edit
	@echo "checking for upgrades..."
	@echo ""
	@cargo upgrade --dry-run
	@echo ""
	@echo "checking for updates..."
	@echo ""
	@cargo update --dry-run

# the release is tagged on the commit GitHub has: only a clean tree, with master pushed
pushed:
	@git diff --quiet HEAD || { echo "uncommitted changes: commit them first"; exit 1; }
	@git fetch -q origin master
	@[ "$$(git rev-parse HEAD)" = "$$(git rev-parse origin/master)" ] || { echo "master is not pushed: push it first"; exit 1; }

publish-github: pushed build-release
	$(eval VERSION=v$(shell cargo metadata --format-version=1 --no-deps | jq -r '.packages[0].version'))
	@cp target/x86_64-unknown-linux-musl/release/$(REPO_NAME) target/$(REPO_NAME)-linux-amd64-musl
	@cd target && sha256sum $(REPO_NAME)-linux-amd64-musl > SHA256SUMS
	@gh release create "$(VERSION)" \
		"target/$(REPO_NAME)-linux-amd64-musl" \
		"target/SHA256SUMS" \
		--repo "$(REPO_OWNER)/$(REPO_NAME)" \
		--title "$(VERSION)" \
		--target "$$(git rev-parse HEAD)" \
		--notes ""
	-@rm target/$(REPO_NAME)-linux-amd64-musl target/SHA256SUMS

.PHONY: build build-release test run clean check-updates pushed publish-github
