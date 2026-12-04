//! Newline-delimited JSON-RPC framing over any async reader/writer.
//!
//! [`run_stdio`] wires this to process stdin/stdout. Protocol messages are the
//! only thing written to the output stream; diagnostics always go to stderr so
//! they can never corrupt the MCP stream.

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::docs_mcp::server::DocsMcpServer;

/// Serves requests from `reader` and writes responses to `writer` until EOF.
///
/// Blank lines are ignored. Notifications produce no response. A read or write
/// failure ends the loop with a diagnostic on stderr.
pub async fn serve<R, W>(server: &DocsMcpServer, reader: R, mut writer: W)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(reader).lines();

    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                if line.trim().is_empty() {
                    continue;
                }
                let Some(response) = server.handle_line(&line).await else {
                    continue;
                };
                if writer.write_all(response.as_bytes()).await.is_err()
                    || writer.write_all(b"\n").await.is_err()
                    || writer.flush().await.is_err()
                {
                    eprintln!("error: failed to write an MCP response to stdout");
                    break;
                }
            }
            Ok(None) => break,
            Err(error) => {
                eprintln!("error: failed to read an MCP request from stdin: {error}");
                break;
            }
        }
    }
}

/// Serves the docs MCP over the process's stdin and stdout.
pub async fn run_stdio(server: &DocsMcpServer) {
    serve(server, tokio::io::stdin(), tokio::io::stdout()).await;
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::docs_mcp::test_support::fixture;

    #[tokio::test]
    async fn serve_answers_requests_and_skips_notifications() {
        let (_dir, index) = fixture();
        let server = DocsMcpServer::new(index);
        let input = concat!(
            "\n",
            r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
        );
        let mut output = Vec::new();

        serve(&server, input.as_bytes(), &mut output).await;

        let text = String::from_utf8(output).expect("utf-8 output");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "only the request gets a response");
        let response: Value = serde_json::from_str(lines[0]).expect("JSON response");
        assert_eq!(response["id"], 7);
        assert_eq!(response["result"], json!({}));
    }

    #[tokio::test]
    async fn serve_reports_parse_errors_with_a_null_id() {
        let (_dir, index) = fixture();
        let server = DocsMcpServer::new(index);
        let mut output = Vec::new();

        serve(&server, b"not json\n".as_slice(), &mut output).await;

        let text = String::from_utf8(output).expect("utf-8 output");
        let response: Value = serde_json::from_str(text.trim()).expect("JSON response");
        assert!(response["error"].is_object());
        assert_eq!(response["id"], Value::Null);
    }
}
