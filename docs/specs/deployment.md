# Deployment

How the service runs on the host, what must exist before its first start, and where its binary comes from.

## Unit

- `deploy/systemd/ratatoskr-chatgpt.service` runs `/usr/local/bin/ratatoskr-chatgpt-archive` as a part of `ratatoskr.target`. It reads `/etc/ratatoskr/chatgpt.conf`, for which `deploy/systemd/chatgpt.conf.example` is the example.
- `ratatoskr-chatgpt-archive check-config` runs first. It loads the settings as the service does, opens nothing, and prints them to stderr without a secret. It exits 0, or 78 with the keys that are wrong.
- The process stops within twice `RATATOSKR__LIMITS__SHUTDOWN_TIMEOUT_MS`, and the unit gives it 35 seconds.
- The limits of memory and CPU are starting values. An import needs about [five times its largest conversation](chatgpt-consumer-export.md).

## User and files

- `deploy/sysusers.d/ratatoskr-chatgpt.conf` declares the user `ratatoskr-chatgpt` and its group. The unit adds the shared group `ratatoskr`, which can enter `/etc/ratatoskr` and write to the log folder.
- The unit can write to two folders and to its log, `/mnt/nvme/ratatoskr/logs/chatgpt.log`. The folders are the blob root and the staging root of the example. systemd does not start the unit when one of them does not exist.
- The staging root belongs to the user `ratatoskr-chatgpt`, because the service sets its mode to 0700 at every start.
- The user can read `/etc/ratatoskr/chatgpt.nkey`, the seed of the NATS identity. This file must also exist before the start.

## Archive account

- `RATATOSKR__RECEIPT__PLATFORM_ACCOUNTS` has one pair, `<platform user uuid>=<account ref>`, for each Platform user. The account ref is a name that the operator chooses: any text that is not empty and has no comma. It need not be a UUID, and it is not the id or the email of the ChatGPT account.
- The first receipt of a mapped user creates the account with this name. Nothing is created by hand.
- The name must stay the same for the life of the archive. Another name is another account, and the user no longer sees what the first one holds.
- Two users cannot have the same name. `check-config` refuses it, because each of them would read the archive of the other.
- `chatgpt-<platform user uuid>` follows all these rules. A playbook can derive it without storing anything.

## Release artifact

- Every commit on `main` whose gate and arm64 smoke test passed has one artifact, `ghcr.io/po4yka/ratatoskr-chatgpt:sha-<full commit SHA>`. It holds the `linux/arm64` binary `ratatoskr-chatgpt-archive`, `SHA256SUMS` and an SPDX SBOM. The [spec of the workspace](https://github.com/po4yka/ratatoskr-workspace/blob/main/docs/specs/release-artifacts.md) has the rules for all repositories.
- `Dockerfile` builds the binary on Debian 12 with glibc 2.36. Its `export` stage holds this binary and nothing else.
- The smoke test, the job `artifact` of `ci.yml`, prepares a database with `deploy/postgres/role.sql`, starts the binary on `aarch64`, waits until `/health/ready` answers `200`, compares the commit in `/version`, sends SIGTERM and expects exit code 0. It does not use systemd and has no event bus, so it shows nothing about the sandbox of the unit, the relay and the consumers.

Tests: `services/chatgpt-archive/tests/unit_file.rs`, `services/chatgpt-archive/tests/boot.rs`.
