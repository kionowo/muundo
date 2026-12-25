# Security policy

## Supported versions

| Version | Supported |
| ------- | --------- |
| 0.1.x   | yes       |

Only the latest 0.1.x release receives security fixes.

## Reporting a vulnerability

Do not open a public issue for a vulnerability. Write to
**security@kionowo.com** with what you found, the version, and the smallest
input or command that shows it. If you can, say whether it needs a particular
language, flag or server configuration.

You can expect an acknowledgement within 5 working days and, once the report is
confirmed, a fix or a mitigation plan within 90 days. The fix is published
with a release note; you are credited there unless you prefer not to be.

## Scope

The engine reads source trees and never runs the code it analyses. A way to make
`muundo`, `muundo-server` or `muundo-mcp` execute code from an analysed tree,
read or write outside the root they were given, or exhaust memory on a
bounded input is a vulnerability. A wrong analysis result is a bug: use a
public issue.
