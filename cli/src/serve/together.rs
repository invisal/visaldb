//! Sends the answers to one request together. pgwire flushes after most messages of an answer,
//! so one small SELECT took up to four writes to the socket, which cost more than the SELECT.

use std::{
    collections::HashMap,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
};

use futures::Sink;
use pgwire::{
    api::{
        ClientInfo, ClientPortalStore, PgWireConnectionState, SessionExtensions, proxy::ProxyHeader,
    },
    messages::{
        PgWireBackendMessage, ProtocolVersion, response::TransactionStatus, startup::SecretKey,
    },
    tokio::tokio_rustls::rustls::pki_types::CertificateDer,
};

/// A client that is not flushed. As in PostgreSQL, what waits goes out when the client asks for
/// it, with Sync or Flush, or when there is much of it, or with an error.
///
/// Except for the answer that begins a COPY: its client waits for it before it sends the rows,
/// and a Sync that came before them is ignored.
pub struct Together<'a, C>(pub &'a mut C);

impl<C> Sink<PgWireBackendMessage> for Together<'_, C>
where
    C: ClientInfo + Sink<PgWireBackendMessage> + Unpin,
{
    type Error = C::Error;

    /// Flushes if too much waits, so a large result does not stay in memory.
    fn poll_ready(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), C::Error>> {
        Pin::new(&mut *self.0).poll_ready(context)
    }

    fn start_send(mut self: Pin<&mut Self>, message: PgWireBackendMessage) -> Result<(), C::Error> {
        Pin::new(&mut *self.0).start_send(message)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), C::Error>> {
        if matches!(self.0.state(), PgWireConnectionState::CopyInProgress(_)) {
            return Pin::new(&mut *self.0).poll_flush(context);
        }
        Poll::Ready(Ok(()))
    }

    fn poll_close(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), C::Error>> {
        Pin::new(&mut *self.0).poll_close(context)
    }
}

impl<C: ClientPortalStore> ClientPortalStore for Together<'_, C> {
    type PortalStore = C::PortalStore;

    fn portal_store(&self) -> &C::PortalStore {
        self.0.portal_store()
    }
}

/// All of them, as those with a default would otherwise not reach the client.
impl<C: ClientInfo> ClientInfo for Together<'_, C> {
    fn socket_addr(&self) -> SocketAddr {
        self.0.socket_addr()
    }

    fn is_secure(&self) -> bool {
        self.0.is_secure()
    }

    fn protocol_version(&self) -> ProtocolVersion {
        self.0.protocol_version()
    }

    fn set_protocol_version(&mut self, version: ProtocolVersion) {
        self.0.set_protocol_version(version);
    }

    fn pid_and_secret_key(&self) -> (i32, SecretKey) {
        self.0.pid_and_secret_key()
    }

    fn set_pid_and_secret_key(&mut self, pid: i32, key: SecretKey) {
        self.0.set_pid_and_secret_key(pid, key);
    }

    fn state(&self) -> PgWireConnectionState {
        self.0.state()
    }

    fn set_state(&mut self, state: PgWireConnectionState) {
        self.0.set_state(state);
    }

    fn transaction_status(&self) -> TransactionStatus {
        self.0.transaction_status()
    }

    fn set_transaction_status(&mut self, status: TransactionStatus) {
        self.0.set_transaction_status(status);
    }

    fn metadata(&self) -> &HashMap<String, String> {
        self.0.metadata()
    }

    fn metadata_mut(&mut self) -> &mut HashMap<String, String> {
        self.0.metadata_mut()
    }

    fn session_extensions(&self) -> &SessionExtensions {
        self.0.session_extensions()
    }

    fn sni_server_name(&self) -> Option<&str> {
        self.0.sni_server_name()
    }

    fn client_certificates<'a>(&self) -> Option<&[CertificateDer<'a>]> {
        self.0.client_certificates()
    }

    fn proxy_header(&self) -> Option<&ProxyHeader> {
        self.0.proxy_header()
    }

    fn proxy_socket_addr(&self) -> Option<SocketAddr> {
        self.0.proxy_socket_addr()
    }

    fn cancel_on_disconnect(&self) -> bool {
        self.0.cancel_on_disconnect()
    }

    fn set_cancel_on_disconnect(&mut self, enabled: bool) {
        self.0.set_cancel_on_disconnect(enabled);
    }
}
