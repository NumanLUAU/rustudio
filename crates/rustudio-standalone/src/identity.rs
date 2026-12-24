//! A hub's long-lived certificate, made on its first run and kept in its data
//! folder. No package holds one.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Serialize, Deserialize)]
pub struct ServerSecrets {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
}

pub fn generate() -> Result<ServerSecrets, String> {
    let made = rcgen::generate_simple_self_signed(vec!["rustudio-play".to_string()])
        .map_err(|e| format!("certificate: {e}"))?;
    Ok(ServerSecrets {
        cert_der: made.cert.der().to_vec(),
        key_der: made.key_pair.serialize_der(),
    })
}

pub fn pin(secrets: &ServerSecrets) -> [u8; 32] {
    Sha256::digest(&secrets.cert_der).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_certificate_has_its_own_pin() {
        let (a, b) = (generate().unwrap(), generate().unwrap());
        assert_ne!(pin(&a), pin(&b));
        assert_eq!(pin(&a), pin(&a.clone()));
        assert!(!a.key_der.is_empty());
    }
}
