# Security policy

## Supported versions

ThunderCraft is pre-1.0 software. Security fixes are applied to the
latest release and to `main`; older releases do not receive fixes.

| Version | Supported          |
| ------- | ------------------ |
| 0.1.x   | :white_check_mark: |
| < 0.1.0 | :x:                |

## Reporting a vulnerability

Please **do not** open a public GitHub issue for a security
vulnerability.

Instead, report it privately using GitHub's
[private vulnerability reporting](https://github.com/jkoornneef/ThunderCraft/security/advisories/new)
("Report a vulnerability" under the Security tab), or email
jim@goldencrater.com.

Please include:

- A description of the issue and its impact
- Steps to reproduce (exact commands, files, or configuration)
- The ThunderCraft version/build you tested

We aim to acknowledge reports within a few days and to ship a fix or
a workaround as promptly as practical. Please give us a reasonable
opportunity to address the issue before disclosing it publicly.

## Local-only surfaces

ThunderCraft's automation servers (MCP over HTTP and the live window
control channel) bind to loopback by default. Binding to a
non-loopback address requires `--allow-remote` and the
`THUNDERCRAFT_MCP_BEARER_TOKEN` environment variable. **Do not expose
the HTTP transport to an untrusted network without a bearer token** —
anyone who can reach it can list, transform, rename, copy, move, and
delete files through the tools. See the MCP server section of the
[README](README.md) for details.
