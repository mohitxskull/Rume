## Summary

<!-- What changes, and why? Link the issue it fixes. -->

## Type

- [ ] Bug fix
- [ ] New feature
- [ ] Breaking change (pre-1.0 clean break)
- [ ] Docs / tooling only

## Verification

<!-- Commands you ran, with results. -->

```bash
cargo fmt --all --check
cargo clippy -j 4 --workspace --all-targets --all-features -- -D warnings
cargo test -j 4 --workspace --lib --all-features
```

## Checklist

- [ ] Tests added or updated (`#[ignore]` is not allowed)
- [ ] Docs or `CHANGELOG.md` updated for user-visible behavior
- [ ] No `unsafe` introduced
- [ ] Breaking changes called out with a migration note
