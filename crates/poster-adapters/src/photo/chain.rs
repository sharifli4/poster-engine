use std::sync::Arc;

use async_trait::async_trait;
use poster_core::{Photo, PhotoProvider, Speaker};
use tracing::warn;

use crate::BoxError;

/// Tries providers in order; the first photo wins. Errors are logged and the next provider
/// is tried. Returns the last error only if every provider failed.
pub struct ChainPhotoProvider {
    providers: Vec<(String, Arc<dyn PhotoProvider>)>,
}

impl ChainPhotoProvider {
    pub fn new() -> Self {
        Self { providers: Vec::new() }
    }

    pub fn then(mut self, name: impl Into<String>, provider: Arc<dyn PhotoProvider>) -> Self {
        self.providers.push((name.into(), provider));
        self
    }
}

impl Default for ChainPhotoProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl PhotoProvider for ChainPhotoProvider {
    async fn fetch_photo(&self, speaker: &Speaker) -> Result<Option<Photo>, BoxError> {
        let mut last_err = None;
        let mut any_ok = false;
        for (name, p) in &self.providers {
            match p.fetch_photo(speaker).await {
                Ok(Some(photo)) => return Ok(Some(photo)),
                Ok(None) => any_ok = true,
                Err(e) => {
                    warn!(provider = %name, speaker = %speaker.name, error = %e, "photo provider failed");
                    last_err = Some(e);
                }
            }
        }
        match last_err {
            Some(e) if !any_ok => Err(e),
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Result<Option<&'static str>, &'static str>);
    #[async_trait]
    impl PhotoProvider for Fixed {
        async fn fetch_photo(&self, _: &Speaker) -> Result<Option<Photo>, BoxError> {
            match self.0 {
                Ok(Some(s)) => Ok(Some(Photo { bytes: vec![], content_type: "x".into(), source: s.into() })),
                Ok(None) => Ok(None),
                Err(e) => Err(e.into()),
            }
        }
    }

    fn speaker() -> Speaker {
        Speaker {
            name: "A".into(),
            job_title: String::new(),
            company: None,
            linkedin_url: None,
            photo_url: None,
            photo_data: None,
        }
    }

    #[tokio::test]
    async fn first_success_wins_after_errors() {
        let chain = ChainPhotoProvider::new()
            .then("a", Arc::new(Fixed(Err("down"))))
            .then("b", Arc::new(Fixed(Ok(None))))
            .then("c", Arc::new(Fixed(Ok(Some("c")))));
        assert_eq!(chain.fetch_photo(&speaker()).await.unwrap().unwrap().source, "c");
    }

    #[tokio::test]
    async fn all_errors_propagate_but_none_is_none() {
        let chain = ChainPhotoProvider::new().then("a", Arc::new(Fixed(Err("down"))));
        assert!(chain.fetch_photo(&speaker()).await.is_err());
        let chain =
            ChainPhotoProvider::new().then("a", Arc::new(Fixed(Err("down")))).then("b", Arc::new(Fixed(Ok(None))));
        assert!(chain.fetch_photo(&speaker()).await.unwrap().is_none());
    }
}
