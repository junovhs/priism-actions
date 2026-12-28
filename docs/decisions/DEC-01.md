+++
becomes = "history"
date = "2026-12-28"
evidence = ["ISS-25", "base:88462be2028fd9f1602220ae90d72960176679ad"]
id = "DEC-01"
revised_at = "2026-12-28T22:04:34.0832942Z"
scope = ["AGENTS.md", "README.md", "PRODUCT.md", "src", "src-tauri"]
status = "accepted"
superseded_by = []
supersedes = []
title = "This product is always called Priism Actions, never just Priism"

[author]
agent = "agent-50048"
person = "junovhs"
+++

# DEC-01: This product is always called Priism Actions, never just Priism

## Context

StrangeSystems has a separate product called Priism. Agents kept shortening Priism Actions to Priism in replies, docs, error messages and issues, which confuses the two.

## Decision

Write the full name Priism Actions everywhere: replies, the app, docs, comments, issues, commit messages and handovers. Priism on its own means only the other product. If the full name reads badly, write 'the app'.

## Why

The owner should not have to rename the product because agents mix up two names.

## Alternatives rejected

Renaming the product was rejected. The owner wants to keep the name and have it used correctly.

## Consequences

AGENTS.md and CLAUDE.md carry the rule so every session reads it. Text about the Priism pilot in PRODUCT.md is correct as it is.
