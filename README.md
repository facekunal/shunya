# Shunya

A centralised, server-side version control system built for thousands of AI agents committing to one large monorepo.

## Problem statement

Git assumes every client holds a copy of the repository and coordinates changes by pushing to a shared branch. With thousands of AI agents committing to one large monorepo, clones and fetches become too heavy, and pushes keep colliding on the same branch.

**Build a centralised, server-side version control system** where clients fetch only what they need, and non-conflicting changes merge without manual rebasing.

## Targets

- 1 million merges a day (about 12/s average, 100+/s peak)
- p99 merge latency under 500 ms
- Checkout cost that depends on the files you use, not on repo size
- No lost or silently overwritten changes, even after crashes

## Out of scope (v1)

Offline work, branches, line-level merging, permissions and Git compatibility.

## Core challenge

Keeping one consistent, ordered history while handling high write concurrency.
