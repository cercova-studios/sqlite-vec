use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{Implementation, RequestId, ServerCapabilities, ServerConfig},
    service::{RxJsonRpcMessage, TxJsonRpcMessage},
    transport::{
        Transport,
        async_rw::{AsyncRwTransport, DEFAULT_MAX_LINE_LENGTH},
    },
};
use serde::Deserialize;
use vecsearch_dsl::validate_request_json;
use std::pin::Pin;
use tokio::{
    io::{self, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream},
    sync::mpsc,
};

// Serde rejects duplicate top-level IDs, including escape-equivalent names.
#[derive(Deserialize)]
struct Envelope {
    id: Option<RequestId>,
}

type Reply = TxJsonRpcMessage<RoleServer>;
type SendReply = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;

pub struct CheckedStdio {
    inner: AsyncRwTransport<RoleServer, DuplexStream, io::Stdout>,
    errors: mpsc::Receiver<Reply>,
    pending: Option<SendReply>,
}

impl Transport<RoleServer> for CheckedStdio {
    type Error = io::Error;

    fn send(&mut self, msg: Reply) -> impl Future<Output = io::Result<()>> + Send + 'static {
        self.inner.send(msg)
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
        loop {
            // rmcp can cancel receive while sending an earlier response. Resume
            // the same rejection on the next poll, using the SDK's sole writer.
            if let Some(send) = &mut self.pending {
                send.await.ok()?;
                self.pending = None;
            }
            tokio::select! {
                biased;
                Some(error) = self.errors.recv() => self.pending = Some(Box::pin(self.inner.send(error))),
                message = self.inner.receive() => return message,
            }
        }
    }

    async fn close(&mut self) -> io::Result<()> {
        self.pending = None;
        self.inner.close().await
    }
}

pub fn stdio() -> (CheckedStdio, tokio::task::JoinHandle<io::Result<()>>) {
    let (reader, writer) = io::duplex(65536);
    let (tx, errors) = mpsc::channel(1);
    let inner = AsyncRwTransport::new_server(reader, io::stdout());
    (
        CheckedStdio {
            inner,
            errors,
            pending: None,
        },
        tokio::spawn(forward(writer, tx)),
    )
}

fn rejection(bytes: &[u8]) -> Option<Reply> {
    let id = match serde_json::from_slice::<Envelope>(bytes) {
        Ok(Envelope { id: None }) => return None, // notification
        Ok(envelope) => envelope.id,
        Err(_) => None,
    };
    Some(Reply::error(ErrorData::invalid_request("Invalid request", None), id))
}

async fn forward(mut output: DuplexStream, errors: mpsc::Sender<Reply>) -> io::Result<()> {
    let mut input = BufReader::new(io::stdin());
    let mut line = Vec::new();
    let mut discarding = false;
    loop {
        line.clear();
        (&mut input)
            .take(DEFAULT_MAX_LINE_LENGTH as u64 + 1)
            .read_until(b'\n', &mut line)
            .await?;
        if line.is_empty() {
            return Ok(());
        }
        if discarding || line.len() > DEFAULT_MAX_LINE_LENGTH {
            discarding = !line.ends_with(b"\n");
            continue;
        }
        if !line.ends_with(b"\n") {
            return Ok(());
        }
        let bytes = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line);
        match validate_request_json(bytes) {
            Ok(()) => output.write_all(&line).await?,
            Err(e) if e.is_data() => {
                let Some(error) = rejection(bytes) else { continue };
                if errors.send(error).await.is_err() {
                    return Ok(());
                }
            }
            Err(_) => continue, // rmcp ignores malformed JSON.
        }
    }
}

pub async fn serve(server: impl ServerHandler) -> Result<(), String> {
    let (transport, forward) = stdio();
    let service = server.serve(transport).await.map_err(|e| e.to_string())?;
    service.waiting().await.map_err(|e| e.to_string())?;
    if forward.is_finished() {
        forward
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn server_info(name: &'static str) -> ServerConfig {
    ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        .with_server_info(Implementation::new(name, env!("CARGO_PKG_VERSION")))
}
