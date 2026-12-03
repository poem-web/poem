use std::ops::{Deref, DerefMut};

use serde::de::DeserializeOwned;

use crate::{FromRequest, Request, RequestBody, Result, error::ParseQueryError};

/// An extractor that can deserialize some type from query string.
///
/// # Errors
///
/// - [`ParseQueryError`]
///
/// # Example
///
/// ```
/// use poem::{
///     Endpoint, Request, Route, get, handler,
///     http::{Method, StatusCode, Uri},
///     test::TestClient,
///     web::Query,
/// };
/// use serde::Deserialize;
///
/// #[derive(Deserialize)]
/// struct CreateDocument {
///     title: String,
///     content: String,
/// }
///
/// #[handler]
/// fn index(Query(CreateDocument { title, content }): Query<CreateDocument>) -> String {
///     format!("{}:{}", title, content)
/// }
///
/// # tokio::runtime::Runtime::new().unwrap().block_on(async {
/// let app = Route::new().at("/", get(index).post(index));
/// let cli = TestClient::new(app);
///
/// let resp = cli
///     .get("/")
///     .query("title", &"foo")
///     .query("content", &"bar")
///     .send()
///     .await;
/// resp.assert_status_is_ok();
/// resp.assert_text("foo:bar").await;
/// # });
/// ```
///
/// # Bracketed query keys
///
/// Bracketed keys such as `search[term]` are read literally. Use Serde field
/// renames to read them into a flat struct, then build the nested value.
/// This example builds a search when both keys are present and splits columns
/// after percent-decoding, so `%2C` also separates columns.
///
/// Try `GET /?search%5Bterm%5D=foo&search%5Bcolumns%5D=bar%2Cbaz`.
///
/// ```
/// use poem::{
///     handler,
///     web::{Json, Query},
/// };
/// use serde::Deserialize;
/// use serde_json::{Value, json};
///
/// #[derive(Deserialize)]
/// struct SearchQuery {
///     #[serde(rename = "search[term]")]
///     term: Option<String>,
///     #[serde(rename = "search[columns]")]
///     columns: Option<String>,
/// }
///
/// #[handler]
/// fn search(Query(query): Query<SearchQuery>) -> Json<Value> {
///     let search = query.term.zip(query.columns).map(|(term, columns)| {
///         let columns: Vec<_> = columns.split(',').collect();
///         json!({ "term": term, "columns": columns })
///     });
///     Json(json!({ "search": search }))
/// }
///
/// # tokio::runtime::Runtime::new().unwrap().block_on(async {
/// # let client = poem::test::TestClient::new(search);
/// # let url = "/?search%5Bterm%5D=foo&search%5Bcolumns%5D=bar%2Cbaz";
/// # let response = client.get(url).send().await;
/// # response.assert_status_is_ok();
/// # let expected = json!({ "search": { "term": "foo", "columns": ["bar", "baz"] } });
/// # response.assert_json(expected).await;
/// # let partial = client.get("/?search%5Bterm%5D=foo").send().await;
/// # partial.assert_json(json!({ "search": null })).await;
/// # });
/// ```
#[derive(Debug, Clone, Eq, PartialEq, Default)]
pub struct Query<T>(pub T);

impl<T> Deref for Query<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for Query<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<T: DeserializeOwned> Query<T> {
    async fn internal_from_request(req: &Request) -> Result<Self, ParseQueryError> {
        Ok(serde_urlencoded::from_str(req.uri().query().unwrap_or_default()).map(Self)?)
    }
}

impl<'a, T: DeserializeOwned> FromRequest<'a> for Query<T> {
    async fn from_request(req: &'a Request, _body: &mut RequestBody) -> Result<Self> {
        Self::internal_from_request(req).await.map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;
    use crate::{handler, test::TestClient};

    #[tokio::test]
    async fn test_query_extractor() {
        #[derive(Deserialize)]
        struct CreateResource {
            name: String,
            value: i32,
        }

        #[handler(internal)]
        async fn index(query: Query<CreateResource>) {
            assert_eq!(query.name, "abc");
            assert_eq!(query.value, 100);
        }

        let cli = TestClient::new(index);
        cli.get("/")
            .query("name", &"abc")
            .query("value", &100)
            .send()
            .await
            .assert_status_is_ok();
    }
}
