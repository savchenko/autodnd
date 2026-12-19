# AutoDND

Watch PipeWire and run commands when capture starts or stops. Log: `journalctl --user -t autodnd`

## Build

Dependencies: `pw-mon`, `pw-dump`, `pactl`.

```sh
cargo test --release --locked
cargo build --release --locked
install -Dm755 target/release/autodnd "$HOME/.local/bin/autodnd"
```

## Usage

```sh
autodnd --on <command> --off <command>
```

Both are executed via `sh -c`.

### Examples

Toggle a [mako](https://github.com/emersion/mako) mode:

```sh
autodnd --on 'makoctl mode -a quiet' --off 'makoctl mode -r quiet'
```

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
