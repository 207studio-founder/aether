# Agent Instructions

## Code Comments & Rationale

- Keep source files free of inline prose comments. Express intent through clear names, types, small functions, and executable tests.
- Keep only directives whose removal breaks a build, lint, or type check (e.g. shebangs, compiler/linter pragmas, `// SAFETY:` when required) and required legal/license notices.
- When touching code, strip redundant prose comments in scope. Before deleting a comment or a guard that looks redundant, check its introducing commit (`git log -S`) and pin any live invariant with a test first.
- Record non-obvious rationale, external constraints, or valid context from removed comments that cannot yet be encoded in names, types, or tests in the commit message body (`Why: path::symbol — reason`), never in external forge comments or `git notes`.
- Because prose comments are absent by policy, inspect local Git history (`git blame`, `git log -S`, `git log -L`, `git log --grep`) when investigating intent; missing or shallow history means unknown, not unneeded.
