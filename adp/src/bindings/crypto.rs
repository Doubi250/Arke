//! Envelopes for application versions. Only ciphertext and random names
//! enter the upload broker. The independent kit needs no Windows profile.
use super::*;
use age::{
    secrecy::{ExposeSecret, SecretString},
    x25519,
};
use ring::{
    rand::SystemRandom,
    signature::{self, Ed25519KeyPair, KeyPair},
};
use std::io::{Read, Write};
use zeroize::{Zeroize, Zeroizing};

#[derive(Serialize, Deserialize)]
pub(super) struct Keys {
    pub binding: String,
    identity: String,
    signing: Vec<u8>,
    public: Vec<u8>,
}
impl Drop for Keys {
    fn drop(&mut self) {
        self.identity.zeroize();
        self.signing.zeroize();
    }
}
impl Keys {
    pub fn generate(binding: &str) -> Result<Self> {
        let private = x25519::Identity::generate();
        let raw = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_| anyhow::anyhow!("cannot generate signing key"))?;
        let signer = Ed25519KeyPair::from_pkcs8(raw.as_ref())
            .map_err(|_| anyhow::anyhow!("invalid signing key"))?;
        Ok(Self {
            binding: binding.to_owned(),
            identity: private.to_string().expose_secret().to_owned(),
            signing: raw.as_ref().to_vec(),
            public: signer.public_key().as_ref().to_vec(),
        })
    }
    fn signer(&self) -> Result<Ed25519KeyPair> {
        let signer = Ed25519KeyPair::from_pkcs8(&self.signing)
            .map_err(|_| anyhow::anyhow!("invalid signing key"))?;
        ensure!(
            signer.public_key().as_ref() == self.public,
            "unexpected verification key"
        );
        Ok(signer)
    }
    fn private(&self) -> Result<x25519::Identity> {
        self.identity
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid recovery key"))
    }
    pub fn fingerprint(&self) -> Result<String> {
        digest_of(&(
            &self.binding,
            &self.public,
            self.private()?.to_public().to_string(),
        ))
    }
    pub fn store(&self, path: &Path) -> Result<()> {
        let bytes = Zeroizing::new(serde_json::to_vec(self)?);
        crate::engine::persist(path, &security::crypt(&bytes, true)?)
    }
    pub fn load(path: &Path, b: &Binding) -> Result<Self> {
        let bytes = Zeroizing::new(security::crypt(&fs::read(path)?, false)?);
        let keys: Self = serde_json::from_slice(&bytes)?;
        ensure!(
            keys.binding == b.id && keys.fingerprint()? == b.recovery,
            "recovery binding or key changed"
        );
        Ok(keys)
    }
    pub fn write_kit(&self, path: &Path, password: &str) -> Result<()> {
        ensure!(
            password.chars().count() >= 12,
            "choose a recovery passphrase with at least 12 characters"
        );
        let recipient = age::scrypt::Recipient::new(SecretString::from(password.to_owned()));
        #[cfg(test)]
        let recipient = {
            let mut r = recipient;
            r.set_work_factor(10);
            r
        };
        let mut temp =
            tempfile::NamedTempFile::new_in(path.parent().context("choose a recovery folder")?)?;
        let mut enc =
            age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))?
                .wrap_output(temp.as_file_mut())?;
        serde_json::to_writer(&mut enc, self)?;
        enc.finish()?;
        temp.as_file_mut().sync_all()?;
        let checked = Self::read_kit(temp.path(), password)?;
        ensure!(
            checked.fingerprint()? == self.fingerprint()?,
            "recovery kit verification failed"
        );
        temp.persist_noclobber(path)?;
        Ok(())
    }
    pub fn read_kit(path: &Path, password: &str) -> Result<Self> {
        ensure!(
            fs::metadata(path)?.len() <= 64 * 1024,
            "invalid recovery kit"
        );
        let private = age::scrypt::Identity::new(SecretString::from(password.to_owned()));
        let mut buf = Zeroizing::new(Vec::new());
        age::Decryptor::new(fs::File::open(path)?)?
            .decrypt(std::iter::once(&private as &dyn age::Identity))?
            .read_to_end(&mut buf)
            .context("recovery kit could not be verified")?;
        let keys: Self = serde_json::from_slice(&buf)?;
        uuid::Uuid::parse_str(&keys.binding)?;
        keys.signer()?;
        keys.private()?;
        Ok(keys)
    }
    pub fn encrypt(
        &self,
        path: &Path,
        write: impl FnOnce(&mut dyn Write) -> Result<()>,
    ) -> Result<()> {
        let recipient = self.private()?.to_public();
        let temp =
            tempfile::NamedTempFile::new_in(path.parent().context("missing object folder")?)?;
        let mut enc =
            age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))?
                .wrap_output(std::io::BufWriter::new(temp.as_file()))?;
        write(&mut enc)?;
        enc.finish()?.flush()?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(path)?;
        Ok(())
    }
    pub fn stream(&self, path: &Path) -> Result<impl Read + use<>> {
        let identity = self.private()?;
        Ok(
            age::Decryptor::new_buffered(std::io::BufReader::new(fs::File::open(path)?))?
                .decrypt(std::iter::once(&identity as &dyn age::Identity))?,
        )
    }
    pub fn sign(&self, path: &Path, record: &impl Serialize) -> Result<()> {
        let plain = Zeroizing::new(serde_json::to_vec(record)?);
        ensure!(plain.len() <= 256 * 1024 * 1024, "oversized version record");
        let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(&plain)?;
        let data = Zeroizing::new(z.finish()?);
        let signature = self.signer()?.sign(&data);
        self.encrypt(path, |w| {
            w.write_all(signature.as_ref())?;
            w.write_all(&data)?;
            Ok(())
        })
    }
    pub fn verify<T: serde::de::DeserializeOwned>(&self, path: &Path) -> Result<T> {
        const MAX: u64 = 256 * 1024 * 1024;
        ensure!(fs::metadata(path)?.len() <= MAX, "oversized version record");
        let mut stream = self.stream(path)?;
        let mut signature_bytes = [0; 64];
        stream.read_exact(&mut signature_bytes)?;
        let mut bytes = Zeroizing::new(Vec::new());
        stream.read_to_end(&mut bytes)?;
        signature::UnparsedPublicKey::new(&signature::ED25519, &self.public)
            .verify(&bytes, &signature_bytes)
            .map_err(|_| anyhow::anyhow!("untrusted version signature"))?;
        let mut plain = Zeroizing::new(Vec::new());
        flate2::read::DeflateDecoder::new(&bytes[..])
            .take(MAX + 1)
            .read_to_end(&mut plain)?;
        ensure!(plain.len() as u64 <= MAX, "oversized version record");
        Ok(serde_json::from_slice(&plain)?)
    }
}
