//! RSA cryptography for AirPlay 1 (RAOP) authentication

use super::CryptoError;

/// RSA key sizes used in RAOP
pub mod sizes {
    /// RSA modulus size (2048 bits)
    pub const MODULUS_BITS: usize = 2048;
    /// RSA modulus size in bytes
    pub const MODULUS_BYTES: usize = 256;
    /// Maximum plaintext size for OAEP (with SHA-1)
    pub const OAEP_MAX_PLAINTEXT: usize = 214; // 256 - 2*20 - 2
    /// PKCS#1 signature size
    pub const SIGNATURE_BYTES: usize = 256;
}

/// Apple's RSA public key used for RAOP authentication
///
/// This is the well-known public key extracted from iTunes.
/// Modulus: 2048 bits, Exponent: 65537
#[derive(Clone)]
pub struct AppleRsaPublicKey {
    inner: rsa::RsaPublicKey,
}

impl From<rsa::RsaPublicKey> for AppleRsaPublicKey {
    fn from(inner: rsa::RsaPublicKey) -> Self {
        Self { inner }
    }
}

impl AppleRsaPublicKey {
    /// The known Apple RSA public key modulus (hex)
    const MODULUS_HEX: &'static str = concat!(
        "e7d744f2a2e2788b6c1f55a08eb70544a8fa7945aa8be6c62ce5f51cbdd4dc6842",
        "fe3d1083dd2edec1bfd4252dc02e6f398bdf0e6148ea84855e2e442da6d62664",
        "f674a1f304929ade4f6893ef2df6e711a8c77a0d91c9d980822e50d12922af",
        "ea40ea9f0e14c0f76938c5f3882fc0323dd9fe55155f51bb5921c201629fd733",
        "52d5e2efaabf9ba048d7b813a2b6767f6c3ccf1eb4ce673d037b0d2ea30c5f",
        "ffeb06f8d08adde409571a9c689fef10728855dd8cfb9a8bef5c8943ef3b5faa",
        "15dde698beddf3599603eb3e6f61372bb628f6559f599a78bf500687aa7f4976c0",
        "562d412956f8989e18a6355bd81597825e0fc875343ec782117625cdbf98447b"
    );

    /// Standard RSA exponent
    const EXPONENT: u32 = 65537;

    /// Load the Apple public key
    pub fn load() -> Result<Self, CryptoError> {
        use crypto_bigint::BoxedUint;

        // Pad hex string to expected length (512 hex chars for 2048 bits)
        let hex = Self::MODULUS_HEX;
        let padded = if hex.len() < sizes::MODULUS_BYTES * 2 {
            format!("{:0>width$}", hex, width = sizes::MODULUS_BYTES * 2)
        } else {
            hex.to_string()
        };

        let n = Option::from(BoxedUint::from_be_hex(&padded, sizes::MODULUS_BITS as u32))
            .ok_or(CryptoError::InvalidPublicKey)?;
        let e = BoxedUint::from(Self::EXPONENT);

        let inner = rsa::RsaPublicKey::new(n, e).map_err(|_| CryptoError::InvalidPublicKey)?;

        Ok(Self { inner })
    }

    /// Encrypt data using RSA-OAEP with SHA-1
    ///
    /// Used to encrypt the AES key for the device
    pub fn encrypt_oaep(&self, plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        use rsa::Oaep;
        use sha1::Sha1;

        if plaintext.len() > sizes::OAEP_MAX_PLAINTEXT {
            return Err(CryptoError::EncryptionFailed(format!(
                "plaintext too long: {} > {}",
                plaintext.len(),
                sizes::OAEP_MAX_PLAINTEXT
            )));
        }

        let padding = Oaep::<Sha1>::new();
        let mut rng = rand::rng();
        self.inner
            .encrypt(&mut rng, padding, plaintext)
            .map_err(|e| CryptoError::EncryptionFailed(e.to_string()))
    }

    /// Verify a PKCS#1 v1.5 signature containing a SHA-1 `DigestInfo` prefix.
    ///
    /// This preserves the original public API. Use
    /// [`Self::verify_pkcs1_unprefixed`] for the observed gen 1 wire variant.
    pub fn verify_pkcs1(&self, message: &[u8], signature: &[u8]) -> Result<(), CryptoError> {
        use rsa::pkcs1v15::{Signature, VerifyingKey};
        use rsa::signature::Verifier;
        use sha1::Sha1;

        let verifying_key = VerifyingKey::<Sha1>::new(self.inner.clone());
        let sig = Signature::try_from(signature).map_err(|_| CryptoError::InvalidSignature)?;
        verifying_key
            .verify(message, &sig)
            .map_err(|_| CryptoError::VerificationFailed)
    }

    /// Verify a raw PKCS#1 v1.5 signature without a `DigestInfo` prefix.
    ///
    /// Used to verify the legacy AirPort's Apple-Response signature directly.
    pub fn verify_pkcs1_unprefixed(
        &self,
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), CryptoError> {
        self.inner
            .verify(rsa::Pkcs1v15Sign::new_unprefixed(), message, signature)
            .map_err(|_| CryptoError::VerificationFailed)
    }
}

/// RSA private key for RAOP server emulation (testing)
///
/// This represents the private key held by AirPlay receivers.
#[derive(Clone)]
pub struct RaopRsaPrivateKey {
    inner: rsa::RsaPrivateKey,
}

impl std::fmt::Debug for RaopRsaPrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RaopRsaPrivateKey(REDACTED)")
    }
}

impl RaopRsaPrivateKey {
    /// Generate a new RSA key pair for testing
    pub fn generate() -> Result<Self, CryptoError> {
        let mut rng = rand::rng();
        let inner = rsa::RsaPrivateKey::new(&mut rng, sizes::MODULUS_BITS)
            .map_err(|_| CryptoError::RngError)?;

        Ok(Self { inner })
    }

    /// Load from PEM-encoded private key
    pub fn from_pem(pem: &str) -> Result<Self, CryptoError> {
        use rsa::pkcs8::DecodePrivateKey;

        let inner =
            rsa::RsaPrivateKey::from_pkcs8_pem(pem).map_err(|_| CryptoError::InvalidKeyLength {
                expected: sizes::MODULUS_BYTES,
                actual: 0,
            })?;

        Ok(Self { inner })
    }

    /// Decrypt RSA-OAEP encrypted data
    ///
    /// Used by receivers to decrypt the AES key
    pub fn decrypt_oaep(&self, ciphertext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        use rsa::Oaep;
        use sha1::Sha1;

        let padding = Oaep::<Sha1>::new();
        self.inner
            .decrypt(padding, ciphertext)
            .map_err(|e| CryptoError::DecryptionFailed(e.to_string()))
    }

    /// Sign data with PKCS#1 v1.5 and a SHA-1 `DigestInfo` prefix.
    ///
    /// This preserves the original public API. Use
    /// [`Self::sign_pkcs1_unprefixed`] for the observed gen 1 response variant.
    pub fn sign_pkcs1(&self, message: &[u8]) -> Result<Vec<u8>, CryptoError> {
        use rsa::pkcs1v15::SigningKey;
        use rsa::signature::{SignatureEncoding, Signer};
        use sha1::Sha1;

        let signing_key = SigningKey::<Sha1>::new(self.inner.clone());
        Ok(signing_key.sign(message).to_vec())
    }

    /// Sign data using raw PKCS#1 v1.5 padding without hashing or a
    /// `DigestInfo` prefix, matching AirPort Apple-Response signatures.
    pub fn sign_pkcs1_unprefixed(&self, message: &[u8]) -> Result<Vec<u8>, CryptoError> {
        self.inner
            .sign(rsa::Pkcs1v15Sign::new_unprefixed(), message)
            .map_err(|e| CryptoError::EncryptionFailed(e.to_string()))
    }

    /// Get the corresponding public key
    pub fn public_key(&self) -> rsa::RsaPublicKey {
        self.inner.to_public_key()
    }
}

#[cfg(test)]
mod known_answer_tests {
    use rsa::pkcs8::EncodePublicKey;
    use sha2::{Digest, Sha256};

    use super::AppleRsaPublicKey;

    #[test]
    fn apple_raop_public_key_matches_reference_fingerprint() {
        let key = AppleRsaPublicKey::load().expect("Apple RAOP public key must be valid");
        let der = key
            .inner
            .to_public_key_der()
            .expect("public key must encode as SubjectPublicKeyInfo");

        // Independently derived from the reference AirPlay RSA public key with
        // `openssl rsa -pubout -outform DER | openssl dgst -sha256`.
        assert_eq!(
            hex::encode(Sha256::digest(der.as_bytes())),
            "e14bc3d4793ca6f8be156fc07c4d41ef22faa082fb88308f3d8426daa5a39ede"
        );
    }

    #[test]
    fn apple_response_matches_airport_express_gen1_signature() {
        use base64::Engine as _;
        use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};

        let challenge = STANDARD_NO_PAD
            .decode("sGSTMmt+8AB8B+ee/KwdHw")
            .expect("known challenge");
        let message = crate::protocol::raop::build_response_message(
            &challenge,
            &std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 0, 25)),
            &[0x00, 0x1f, 0xf3, 0xf8, 0xcc, 0x70],
        );
        assert_eq!(message.len(), 32);
        assert_eq!(
            hex::encode(&message),
            "b06493326b7ef0007c07e79efcac1d1fc0a80019001ff3f8cc70000000000000"
        );

        // Public, unprefixed RSA signature observed from an AirPort4,107.
        let signature = STANDARD
            .decode(concat!(
                "geoCXYgs8nDXfLunNKMgZtllPf8+jiamN17qF5cWI7dtdJsM9z2XfaF2v/nUjHa",
                "T4Hf2M2Pdw8XH0npvn6Xmga0FPaEqoG/MmdM7KN/wi/Yo1s1a8zMyeL6SVFPJIJX",
                "CdqmBbJQ/IE74LhuyOlqYTJR/hWk0II4BB1eI0sJbJoAhOitqfIRtFnGaod7iDXU",
                "53gcXX2INKDZudg1T/sz9EDJ97i2TU2Mjy4ssko5mm0DaYUXLcUtpA0ItdamWgku",
                "C6mJe4u8Vc8pT1Alc/xn2UJHDQ7m6xSIxp7pgdndErpwR4RHGVjQUxf6phr9Fq0k",
                "WrW3EmYtLJZsMOkS1XWMqcA=="
            ))
            .expect("signature encoding");
        let key = AppleRsaPublicKey::load().expect("Apple RAOP key");
        key.verify_pkcs1_unprefixed(&message, &signature)
            .expect("physical Apple-Response must verify with raw PKCS#1 v1.5");
    }

    #[test]
    fn signature_variants_do_not_substitute_for_one_another() {
        let private = super::RaopRsaPrivateKey::generate().expect("test key");
        let message = b"signature-format-compatibility";
        let standard = private.sign_pkcs1(message).expect("standard signature");
        let raw = private
            .sign_pkcs1_unprefixed(message)
            .expect("gen 1 signature");
        assert_ne!(standard, raw);

        let public = super::AppleRsaPublicKey::from(private.public_key());
        public
            .verify_pkcs1(message, &standard)
            .expect("standard verification");
        public
            .verify_pkcs1_unprefixed(message, &raw)
            .expect("legacy verification");
        assert!(public.verify_pkcs1(message, &raw).is_err());
        assert!(public.verify_pkcs1_unprefixed(message, &standard).is_err());
    }
}
