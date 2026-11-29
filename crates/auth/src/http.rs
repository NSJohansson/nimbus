// SPDX-License-Identifier: MIT
//! Minimal HTTP abstraction so clients depend on a trait, not reqwest
//! (DIP): the composition root (CLI) supplies the reqwest adapter; tests can
//! supply a mock.

use std::sync::Arc;

/// Transport-agnostic HTTP client. `ReqBuilder` mirrors the small subset of
/// `reqwest::RequestBuilder` the codebase uses.
pub trait Http: Send + Sync {
    fn request(&self, method: reqwest::Method, url: &str) -> ReqBuilder;
    fn get(&self, url: &str) -> ReqBuilder {
        self.request(reqwest::Method::GET, url)
    }
    fn post(&self, url: &str) -> ReqBuilder {
        self.request(reqwest::Method::POST, url)
    }
    fn put(&self, url: &str) -> ReqBuilder {
        self.request(reqwest::Method::PUT, url)
    }
}

pub struct ReqBuilder(reqwest::RequestBuilder);

impl ReqBuilder {
    pub fn header(self, key: &str, value: impl AsRef<str>) -> Self {
        ReqBuilder(self.0.header(key, value.as_ref()))
    }
    pub fn json<T: serde::Serialize + ?Sized>(self, body: &T) -> Self {
        ReqBuilder(self.0.json(body))
    }
    pub fn query<T: serde::Serialize + ?Sized>(self, query: &T) -> Self {
        ReqBuilder(self.0.query(query))
    }
    pub async fn send(self) -> reqwest::Result<reqwest::Response> {
        self.0.send().await
    }
}

impl Http for reqwest::Client {
    fn request(&self, method: reqwest::Method, url: &str) -> ReqBuilder {
        ReqBuilder(self.request(method, url))
    }
}

/// Convenience: wrap any reqwest client as the trait object clients hold.
pub fn shared(client: reqwest::Client) -> Arc<dyn Http> {
    Arc::new(client)
}
