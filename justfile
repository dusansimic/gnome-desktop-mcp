# Desktop tests run on at most max(1, nproc - 2) threads, and never more than 4.
threads := `n=$(( $(nproc) - 2 )); [ "$n" -lt 1 ] && n=1; [ "$n" -gt 4 ] && n=4; echo "$n"`

default:
    @just --list

build:
    cargo build --all-targets

lint:
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo deny check
    @if command -v shellcheck >/dev/null; then shellcheck ci/*.sh && shellcheck -s sh src/desktop/watchdog.sh; else echo "shellcheck not installed, skipping"; fi

test-unit:
    cargo test --lib --bins

# Needs GNOME Shell, PipeWire and logind; see ci/with-services.sh for containers.
test-integration:
    cargo test --test integration -- --test-threads={{threads}}

# How exact is the clock of recipes? Needs a quiet machine, so it is not part of `test`.
test-timing:
    cargo test --test integration timing_ -- --ignored --nocapture --test-threads=1

test-e2e:
    cargo test --test e2e -- --test-threads={{threads}}

test: test-unit test-integration test-e2e

# Runs lint and every test suite in a Fedora container, like GitHub Actions.
ci:
    ci/run-local.sh

# Checks a release tag against Cargo.toml and shows its release notes: just release-check v0.1.0-rc.1
release-check tag:
    ci/release-version.sh {{tag}}
    ci/release-notes.sh {{tag}}
