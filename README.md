# grove

`grove` manages repos laid out as a repo dir holding a main checkout plus git worktrees, optionally grouped under a repos root.

```
<root>\                 optional; marked by grove.root.toml
  <repo>\               marked by grove.repo.toml
    <repo>\             main checkout
    worktrees\<name>\   linked worktrees
```

Status: early development. Full documentation will follow.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
