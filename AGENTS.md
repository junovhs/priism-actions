# Working on Priism Actions

## The name

This product is **Priism Actions**. Always write the full name: in replies, the app, docs, code comments, issues, commit messages and handovers.

**Priism** on its own is a different StrangeSystems product. Use it only when you mean that product, such as the Priism pilot in [PRODUCT.md](PRODUCT.md). Never shorten Priism Actions to "Priism", even when the meaning seems obvious. If a sentence reads badly with the full name, write "the app".

## Tests

Tests that run on every check must finish in about 30 seconds in total, once built. Add only the ones that would catch a problem that matters. Slow or exhaustive checks, such as every break-in attempt or a full build of a real app, belong in a nightly run.
