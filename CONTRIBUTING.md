# Contributing

Thanks for helping. You can write in English or Spanish.

**Problems and ideas** go in [Issues](https://github.com/f1oRi14/clipzy/issues/new/choose).
Reports from Intel graphics are especially useful: nobody has tried them yet.

**Code.** For anything bigger than a small fix, open an issue first, so that you do not
work on something that will not fit. clipzy should stay light and simple.

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) explains how the code is organized and what
is easy to break. Before a pull request, run:

```powershell
cargo fmt -p clipzy -p clipzy-core
cargo clippy -p clipzy -p clipzy-core --all-targets -- -D warnings
cargo test -p clipzy -p clipzy-core
```

If you changed capture, video or audio, also run the tests that need real devices, and
say which graphics card and version of Windows you used:

```powershell
cargo test -p clipzy -- --ignored --test-threads=1
```
