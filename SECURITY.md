# Security Policy

GroveShell runs unelevated alongside Explorer. Its desktop features use
global input hooks and communicate over local named pipes.

## Reporting a vulnerability

Please do not open a public GitHub issue for security reports. Instead,
open a private security advisory on this repository (GitHub Security
Advisories) or contact the maintainer directly if that isn't available yet.
Include reproduction steps, affected version/commit, and impact.

We aim to acknowledge reports within 5 business days.
We triage and track all reports. Fix timelines vary.

## Scope notes

- Named-pipe IPC is local-only and not intended to be reachable remotely.
- Window titles, executable paths, and other window metadata are treated as
  untrusted input throughout the codebase.
