# {{name}}

A Rume package.

## Usage

Install the package explicitly on the application builder:

```rust
use rume::app::Rume;

let app = Rume::new().package({{struct_name}}::new());
```

Packages are plain values: there is no registry or auto-discovery. See the
[Rume documentation](https://rume.dev) for the `RumePackage` contract.

## Development

```sh
cargo test
```
