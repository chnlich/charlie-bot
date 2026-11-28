//! The outbound HTTP client: the proxy, trust roots and redirect handling that a [`Policy`] names, and the process's
//! rustls crypto provider.

use std::sync::{Arc, Mutex};

use reqwest::Proxy;

pub use crate::transport::{ClientError, Settings};
pub use charliebot_core::tls::ensure_crypto_provider;

/// The process's shared client, built from the process environment on first use, and dropped by
/// [`close_shared_client`] at shutdown.
static SHARED: Mutex<Option<reqwest::Client>> = Mutex::new(None);

/// Which outbound client [`client_with`] builds. The two policies differ in the proxy variables they read, the trust
/// roots they verify certificates against, and whether they follow redirects.
pub enum Policy<'a> {
  /// The shared client: the HTTPS proxy that `Settings` names, with its `NO_PROXY` list, and the roots of
  /// `SSL_CERT_FILE` or else the platform's store. A bundle with an unparsable certificate, or with none, fails the
  /// build. A 3xx response is returned as it arrived: redirects are never followed.
  Shared(&'a Settings),
  /// reqwest's own defaults. The client reads `ALL_PROXY`, `HTTP_PROXY`, `HTTPS_PROXY` and `NO_PROXY` (and their
  /// lowercase forms) from the environment. It verifies certificates with the platform's verifier. On Linux that
  /// verifier takes its roots from `rustls-native-certs`: the bundle that `SSL_CERT_FILE` or `SSL_CERT_DIR` names when
  /// either is set, else the system store. It skips unparsable certificates, and the build fails with reqwest's message
  /// when no root loads. A redirect is followed up to reqwest's limit when `follow_redirects` is set, and returned as
  /// the response otherwise.
  Reqwest { follow_redirects: bool },
}

/// The shared client with `settings`: [`Policy::Shared`].
pub fn client(settings: &Settings) -> Result<reqwest::Client, ClientError> {
  client_with(Policy::Shared(settings))
}

/// The outbound client that `policy` names.
pub fn client_with(policy: Policy<'_>) -> Result<reqwest::Client, ClientError> {
  match policy {
    Policy::Shared(settings) => {
      let tls = crate::transport::tls_config(settings.cert_file.as_deref())?;
      let proxy_settings = crate::transport::proxy_settings(settings)?;
      let mut builder =
        reqwest::Client::builder().use_preconfigured_tls(tls).no_proxy().redirect(reqwest::redirect::Policy::none());
      if let Some(proxy_settings) = proxy_settings {
        let proxy_settings = Arc::new(proxy_settings);
        builder = builder.proxy(Proxy::custom(move |url: &reqwest::Url| {
          proxy_settings.should_proxy_http_url(url).then(|| proxy_settings.url.clone())
        }));
      }
      Ok(builder.build()?)
    }
    Policy::Reqwest { follow_redirects } => {
      // The workspace's reqwest enables `rustls-no-provider`, so its client panics until a process provider is set.
      ensure_crypto_provider();
      let redirect =
        if follow_redirects { reqwest::redirect::Policy::default() } else { reqwest::redirect::Policy::none() };
      Ok(reqwest::Client::builder().redirect(redirect).build()?)
    }
  }
}

/// A clone of the shared client, built on the first call. A clone shares the connection pool, so a holder that keeps
/// one past [`close_shared_client`] keeps its connections open.
pub fn shared_client() -> Result<reqwest::Client, ClientError> {
  let mut shared = SHARED.lock().expect("the shared client lock is never poisoned");
  if let Some(existing) = shared.as_ref() {
    return Ok(existing.clone());
  }
  let built = client(&Settings::from_env())?;
  *shared = Some(built.clone());
  Ok(built)
}

/// Drop the shared client, as `close_http_client()` does, and return whether one was open. Its connections close once
/// the last clone of it is dropped.
pub fn close_shared_client() -> bool {
  SHARED.lock().expect("the shared client lock is never poisoned").take().is_some()
}
