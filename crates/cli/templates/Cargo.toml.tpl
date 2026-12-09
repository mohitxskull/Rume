[package]
name = "{{name}}"
version = "0.1.0"
edition = "2024"

[dependencies]
{{rume_dependency}}
axum = "0.8.9"
garde = { version = "0.23.0", features = ["derive"] }
serde = { version = "1.0.229", features = ["derive"] }
serde_json = "1.0"
tokio = { version = "1.54.1", features = ["full"] }

[dev-dependencies]
{{rume_dev_dependency}}
