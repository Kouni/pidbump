# Security Policy

## Supported versions

Only the [latest release](https://github.com/Kouni/pidbump/releases/latest) gets fixes. Version 0.3.0 has a lock-file weakness that 0.3.1 fixed; please do not use it.

## Reporting a vulnerability

Report it privately: [open a private advisory](https://github.com/Kouni/pidbump/security/advisories/new). Please do not open a public issue.

Say which version, which OS, what an attacker needs to have, and what they get. This is a one-person project; expect a first answer within about a week.

## What counts

In scope:

- pidbump signalling, killing or waiting on a process it did not create
- pidbump leaving processes or zombies behind, or exhausting the process table
- another local user making pidbump do something beyond refusing to start
- anything in the release workflow that lets someone else publish or alter a release

Not a vulnerability:

- **"It makes the PID counter wrap."** That is the feature.
- "A process got a predictable PID afterwards." PIDs were never a secret.
- Problems that need the binary to be setuid or run as root. It needs no privileges; do not give it any.

## Known limits

These are known and documented, not secrets:

- The release binary is not signed with an Apple Developer ID and is not notarized. macOS will quarantine a downloaded copy.
- The `.sha256` file is served from the same place as the archive. It detects a broken download, not a compromised release.
- On systems with a shared temporary directory (Linux `/tmp`), another local user can create `pidbump-<uid>.lock` first. pidbump then refuses to start and says why. It does not use the file. Because pidbump removes its lock file when a run ends, the name is free between runs.
- A run creates around 100,000 short-lived processes. Process auditing and endpoint security tools will record all of them.
