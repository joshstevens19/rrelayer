use crate::wallet::WalletError;
use crate::yaml::GcpSecretManagerProviderConfig;
use google_secretmanager1::{hyper_rustls, hyper_util, yup_oauth2, SecretManager};
use std::path::Path;
use std::sync::Arc;

pub async fn get_gcp_secret(
    project_path: &Path,
    config: &GcpSecretManagerProviderConfig,
) -> Result<String, WalletError> {
    let key_path = project_path.join(&config.service_account_key_path);

    let service_account_key =
        yup_oauth2::read_service_account_key(&key_path).await.map_err(|e| {
            WalletError::ConfigurationError {
                message: format!("Failed to read service account key: {}", e),
            }
        })?;

    let project_id =
        service_account_key.project_id.clone().ok_or(WalletError::ConfigurationError {
            message: "No project_id found in service account key".to_string(),
        })?;

    let auth = yup_oauth2::ServiceAccountAuthenticator::builder(service_account_key)
        .build()
        .await
        .map_err(|e| WalletError::AuthenticationError {
            message: format!("Failed to create authenticator: {}", e),
        })?;

    // hyper-rustls 0.27.11 deprecates `with_native_roots` because it selects the
    // process CryptoProvider implicitly. Keep the OS trust roots and the provider
    // already installed for this process (ring at rrelayer startup, unless the
    // host installed one first).
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_provider_and_native_roots(gcp_tls_provider())
        .map_err(|e| WalletError::ConfigurationError {
            message: format!("Failed to create HTTPS connector: {}", e),
        })?
        .https_or_http()
        .enable_http1()
        .build();

    let hyper_client =
        hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
            .build(https);

    let client = SecretManager::new(hyper_client, auth);

    let version = config.version.as_deref().unwrap_or("latest");
    let secret_path = format!("projects/{}/secrets/{}/versions/{}", project_id, config.id, version);

    let result =
        client.projects().secrets_versions_access(&secret_path).doit().await.map_err(|e| {
            WalletError::ApiError { message: format!("Failed to access secret: {}", e) }
        })?;

    let secret_data = result
        .1
        .payload
        .and_then(|payload| payload.data)
        .ok_or(WalletError::ApiError { message: "No secret data found".to_string() })?;

    let secret_string = String::from_utf8(secret_data)?;

    let secret_key = config.key.clone();
    let secret_json: serde_json::Value = serde_json::from_str(&secret_string)?;

    let key_value = secret_json.get(&secret_key).and_then(|v| v.as_str()).ok_or(
        WalletError::ConfigurationError {
            message: format!("Key '{}' not found in secret or is not a string", secret_key),
        },
    )?;

    Ok(key_value.to_string())
}

/// The rustls provider the GCP HTTPS client should use.
///
/// Prefer the process default so an embedder that installed a provider keeps it.
/// If none is installed yet, use the same ring provider rrelayer installs at
/// startup. rustls 0.23.48 deprecates ring's `default_provider`; it stays until
/// the TLS backend moves.
fn gcp_tls_provider() -> Arc<rustls::crypto::CryptoProvider> {
    if let Some(provider) = rustls::crypto::CryptoProvider::get_default() {
        return Arc::clone(provider);
    }

    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}
