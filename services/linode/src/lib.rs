//! A client for the Linode API.

use std::borrow::Cow;
use std::fmt;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::time::Duration;

use api_client::ApiClient;
use api_client::BearerAuth;
use api_client::PaginatedData;
use api_client::RequestBuilder;
use api_client::Secret;
use api_client::response::ResponseBodyExt as _;
use api_client::response::ResponseExt as _;
use api_client::uri::UriExtension as _;
use futures::Stream;
use futures::TryStreamExt;
use futures::stream::StreamExt;
use hyperdriver::Body;
use thiserror::Error;

use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Results from the Linode API can be errors or data.
pub type Result<T, E = LinodeError> = std::result::Result<T, E>;

/// An empty hashmap, useful for deserializing empty objects
/// in JSON responses from the Linode API.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct Empty(std::collections::HashMap<String, ()>);

/// A client for the Linode API.
#[derive(Debug, Clone)]
pub struct LinodeClient {
    inner: ApiClient<BearerAuth>,
}

impl LinodeClient {
    /// Create a new Linode client from the `LINODE_API_TOKEN` environment variable.
    pub fn from_env() -> Self {
        let token =
            std::env::var("LINODE_API_TOKEN").expect("LINODE_API_TOKEN environment variable");
        LinodeClient {
            inner: ApiClient::new_bearer_auth(
                "https://api.linode.com/v4/".parse().unwrap(),
                Secret::from(token),
            ),
        }
    }

    /// Create a new Linode client from a configuration.
    pub fn from_config(config: &LinodeConfiguration) -> Self {
        LinodeClient {
            inner: ApiClient::new_bearer_auth(
                "https://api.linode.com/v4/".parse().unwrap(),
                config.token.clone(),
            ),
        }
    }

    /// Create a new Linode client from a token.
    pub fn new<S: Into<Cow<'static, str>>>(token: S) -> Self {
        LinodeClient {
            inner: ApiClient::new_bearer_auth(
                "https://api.linode.com/v4/".parse().unwrap(),
                Secret::from(token.into()),
            ),
        }
    }

    /// Access the inner API Client
    pub fn api_client(&self) -> &ApiClient<BearerAuth> {
        &self.inner
    }

    async fn execute(&self, request: http::Request<Body>) -> Result<String> {
        let resp = self.inner.execute(request).await?;
        let status = resp.status();
        let body = resp.text().await.map_err(api_client::Error::ResponseBody)?;

        if !status.is_success() {
            tracing::error!("Error response from linode: {:?}", status);

            // Proxies and load balancers can answer with a body which isn't a
            // Linode error. Keep the status and the raw text.
            let errors = serde_json::de::from_str(&body).unwrap_or_else(|_| ErrorResponse {
                errors: vec![ApiError {
                    reason: body.clone(),
                }],
            });
            return Err(LinodeApiError::new(status, errors).into());
        }

        Ok(body)
    }

    async fn execute_and_deserialize<T>(&self, builder: RequestBuilder) -> Result<T>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let body = self
            .execute(builder.build().map_err(api_client::Error::from)?)
            .await?;
        Ok(serde_json::de::from_str(&body)?)
    }

    #[allow(unused)]
    async fn get<T>(&self, endpoint: &str) -> Result<T>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let request = self.inner.get(endpoint);
        self.execute_and_deserialize(request).await
    }

    fn get_paginated<T>(
        &self,
        endpoint: &str,
    ) -> api_client::Paginated<BearerAuth, T, PaginatedData<T, Paginator>> {
        let request = self
            .inner
            .get(endpoint)
            .body(Body::empty())
            .build()
            .unwrap();
        api_client::Paginated::new(self.inner.clone(), request)
    }

    async fn post<D, T>(&self, endpoint: &str, data: &D) -> Result<T>
    where
        D: Serialize + Send,
        T: DeserializeOwned + Send + 'static,
    {
        let request = self.inner.post(endpoint).json(data)?;
        self.execute_and_deserialize(request).await
    }

    async fn put<D, T>(&self, endpoint: &str, data: &D) -> Result<T>
    where
        D: Serialize + Send,
        T: DeserializeOwned + Send + Sync + 'static,
    {
        let request = self.inner.put(endpoint).json(data)?;
        self.execute_and_deserialize(request).await
    }

    async fn delete<T>(&self, endpoint: &str) -> Result<T>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let request = self.inner.delete(endpoint);
        self.execute_and_deserialize(request).await
    }

    /// List all Linode instances.
    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn list_linode_instances(&self) -> impl Stream<Item = Result<Instance>> + use<> {
        self.get_paginated("linode/instances")
            .map_ok(Instance::new)
            .map_err(|error| LinodeError::Request(api_client::Error::ResponseBody(error)))
    }

    /// List all Linode instances.
    #[deprecated(note = "misspelled; use `list_linode_instances`")]
    pub async fn list_lindoe_instances(&self) -> impl Stream<Item = Result<Instance>> + use<> {
        self.list_linode_instances().await
    }

    /// List all domains managed by Linode.
    #[tracing::instrument(level = "debug", skip(self))]
    pub fn list_linode_domains(&self) -> Paginated<Domain> {
        self.get_paginated("domains")
    }

    /// Get a linode domain by its ID.
    pub async fn get_linode_domain_by_id(&self, id: &DomainID) -> Result<Domain> {
        self.get(&format!("domains/{id}/")).await
    }

    /// Get a linode domain by its name.
    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn get_linode_domain(&self, domain: &str) -> Result<Option<Domain>> {
        match self
            .get_paginated("domains")
            .try_filter(|item: &Domain| std::future::ready(item.domain() == domain))
            .next()
            .await
        {
            Some(Ok(domain)) => Ok(Some(domain)),
            Some(Err(err)) => Err(api_client::Error::ResponseBody(err).into()),
            None => Ok(None),
        }
    }

    /// List all records for a domain.
    #[tracing::instrument(level = "debug", skip(self))]
    pub fn list_linode_domain_records(
        &self,
        domain: &Domain,
    ) -> impl futures::Stream<Item = Result<Record>> + use<> {
        let endpoint = format!("domains/{}/records", domain.id());
        let id = domain.id();

        let records: Paginated<GetDomainRecord> = self.get_paginated(&endpoint);
        records.map(move |record| {
            let record = record.map_err(api_client::Error::ResponseBody)?;
            Ok(Record::new(record, id))
        })
    }

    /// Create a new domain record in Linode.
    pub async fn create_linode_domain_record(
        &self,
        domain: &Domain,
        record: &RecordType,
        name: &SubDomain,
        target: &str,
    ) -> Result<Record> {
        let endpoint = format!("domains/{}/records", domain.id());
        let record = CreateDomainRecord {
            r#type: *record,
            target: target.into(),
            name: name.with_domain(domain),
            ttl: Duration::from_secs(60 * 60),
        };

        let record: GetDomainRecord = self.post(&endpoint, &record).await?;
        tracing::debug!("Created domain {:?} to {}", record.r#type, record.target);
        Ok(Record::new(record, domain.id()))
    }

    /// Get a domain record by its name and type.
    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn get_linode_domain_record(
        &self,
        domain: &Domain,
        record: &RecordType,
        name: &SubDomain,
    ) -> Result<Option<Record>> {
        // An error while listing must not look like a missing record, or a
        // caller which creates missing records would add a duplicate.
        let record = self
            .list_linode_domain_records(domain)
            .try_filter(move |rec| std::future::ready(rec.name() == name && rec.r#type() == record))
            .try_next()
            .await?;

        Ok(record)
    }

    /// Update a domain record in Linode.
    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn set_linode_domain_record(
        &self,
        recordid: &RecordID,
        record: &RecordType,
        name: &SubDomain,
        target: &str,
    ) -> Result<()> {
        let domain = self.get_linode_domain_by_id(&recordid.domain()).await?;

        let endpoint = format!("domains/{}/records/{}", recordid.domain(), recordid.record);
        let record = UpdateDomainRecord {
            r#type: *record,
            target: target.into(),
            name: name.with_domain(&domain),
        };

        let record: GetDomainRecord = self.put(&endpoint, &record).await?;
        tracing::debug!("Updated domain {:?} to {}", record.r#type, record.target);
        Ok(())
    }

    /// Delete a domain record in Linode.
    pub async fn delete_linode_domain_record(&self, recordid: &RecordID) -> Result<()> {
        let endpoint = format!("domains/{}/records/{}", recordid.domain(), recordid.record);

        let id = *recordid;
        self.delete::<Empty>(&endpoint).await?;

        tracing::debug!("Deleted domain record {}", id);
        Ok(())
    }
}

/// Errors that can occur when interacting with the Linode API.
#[derive(Debug, Error)]
pub enum LinodeError {
    /// An error returned by the Linode API.
    #[error("Linode API Error: {0}")]
    ApiError(#[from] LinodeApiError),

    /// An error occured while sending the HTTP request.
    #[error("Request Error: {0}")]
    Request(#[from] api_client::error::Error),

    /// An error occured while deserializing the response body.
    #[error(transparent)]
    Serde(#[from] serde_json::Error),

    /// A resource was not found.
    #[error("{kind} not found: {value}")]
    NotFound {
        /// The reource kind
        kind: &'static str,
        /// The value that was not found
        value: String,
    },

    /// A request was sent for a record that does not match
    /// the domain it belongs to.
    #[error("Domain {0} does not match record {1}")]
    DomainMismatch(DomainID, RecordID),
}

/// A Linode API error message.
#[derive(Debug, Clone, Deserialize)]
pub struct ApiError {
    reason: String,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("reason: ")?;
        f.write_str(&self.reason)
    }
}

/// A Linode API error response.
#[derive(Debug, Clone, Deserialize)]
pub struct ErrorResponse {
    /// A list of errors returned by the Linode API.
    pub errors: Vec<ApiError>,
}

impl fmt::Display for ErrorResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Linode API Errors: \n")?;
        for error in &self.errors {
            f.write_str(&error.reason)?;
            f.write_str("\n")?;
        }
        Ok(())
    }
}

/// Write a status code with its canonical reason, such as `502 Bad Gateway`.
fn write_status(f: &mut fmt::Formatter<'_>, status: http::StatusCode) -> fmt::Result {
    match status.canonical_reason() {
        Some(reason) => write!(f, "{} {}", status.as_u16(), reason),
        None => write!(f, "{}", status.as_u16()),
    }
}

/// Error response from the Linode API, including HTTP status code and error messages.
#[derive(Debug, Clone)]
pub struct LinodeApiError {
    status: http::StatusCode,
    errors: Vec<ApiError>,
}

impl LinodeApiError {
    /// Create a new Linode API error.
    pub fn new(status: http::StatusCode, errors: ErrorResponse) -> Self {
        Self {
            status,
            errors: errors.errors,
        }
    }
}

impl fmt::Display for LinodeApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_status(f, self.status)?;
        f.write_str(" API Errors: \n")?;
        for error in &self.errors {
            f.write_str(&error.reason)?;
            f.write_str("\n")?;
        }
        Ok(())
    }
}

impl std::error::Error for LinodeApiError {}

/// Configuration for the Linode API.
#[derive(Debug, Clone, Deserialize)]
pub struct LinodeConfiguration {
    /// API token
    pub token: Secret,
}

impl LinodeConfiguration {
    /// Create a new Linode API client from this configuration.
    pub fn client(&self) -> LinodeClient {
        LinodeClient::from_config(self)
    }
}

/// Newtype wrapper for IDs returned by linode, which are usize.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Hash)]
pub struct LinodeID(usize);

impl fmt::Display for LinodeID {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Kinds of subdomain that can be created in Linode domain records.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(into = "String")]
pub enum SubDomain {
    /// A specific, named subdomain.
    Named(String),

    /// The "empty" subdomain, which is the root domain.
    Root,

    /// A wildcard subdomain, which matches any subdomain.
    Wildcard,
}

impl fmt::Display for SubDomain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl SubDomain {
    /// Get the string form of the subdomain with the given domain.
    pub fn with_domain(&self, domain: &Domain) -> String {
        match self {
            SubDomain::Named(name) => format!("{}.{}", name.trim_end_matches('.'), domain.name()),
            SubDomain::Root => domain.name().into(),
            SubDomain::Wildcard => format!("*.{}", domain.name()),
        }
    }

    /// Get the string form of the subdomain for use in DNS records.
    pub fn as_str(&self) -> &str {
        match self {
            SubDomain::Named(name) => name.as_str(),
            SubDomain::Root => "@",
            SubDomain::Wildcard => "*",
        }
    }
}

impl PartialEq<str> for SubDomain {
    fn eq(&self, other: &str) -> bool {
        match other {
            "" => self == &SubDomain::Root,
            "@" => self == &SubDomain::Root,
            "*" => self == &SubDomain::Wildcard,
            _ => self.as_str() == other,
        }
    }
}

impl PartialEq<SubDomain> for str {
    fn eq(&self, other: &SubDomain) -> bool {
        other.eq(self)
    }
}

impl From<&str> for SubDomain {
    fn from(value: &str) -> Self {
        match value {
            "" => SubDomain::Root,
            "@" => SubDomain::Root,
            "*" => SubDomain::Wildcard,
            _ => SubDomain::Named(value.into()),
        }
    }
}

impl From<String> for SubDomain {
    fn from(value: String) -> Self {
        match value.as_str() {
            "" => SubDomain::Root,
            "@" => SubDomain::Root,
            "*" => SubDomain::Wildcard,
            _ => SubDomain::Named(value),
        }
    }
}

/// DNS record types that can be created in Linode domain records.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[allow(clippy::upper_case_acronyms)]
pub enum RecordType {
    /// A record type that maps a domain to an IPv4 address.
    A,

    /// A record type that maps a domain to an IPv6 address.
    AAAA,

    /// A record type that maps a domain to another domain.
    CNAME,

    /// A record type that stores arbitrary text data.
    TXT,

    /// A record type that stores service location data.
    SRV,

    /// A record type that stores mail exchange data.
    MX,

    /// A record type that stores name server data.
    NS,

    /// A record type that stores certificate authority data.
    CAA,

    /// A record type that stores pointer data.
    PTR,
}

impl fmt::Display for RecordType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            RecordType::A => "A",
            RecordType::AAAA => "AAAA",
            RecordType::CNAME => "CNAME",
            RecordType::TXT => "TXT",
            RecordType::SRV => "SRV",
            RecordType::MX => "MX",
            RecordType::NS => "NS",
            RecordType::CAA => "CAA",
            RecordType::PTR => "PTR",
        };

        f.write_str(name)
    }
}

#[derive(Debug, Deserialize)]
struct GetDomainRecord {
    r#type: RecordType,
    name: String,
    target: String,
    id: LinodeID,
}

#[derive(Debug, Serialize)]
struct CreateDomainRecord {
    r#type: RecordType,
    target: String,
    name: String,

    #[serde(rename = "ttl_sec", serialize_with = "crate::serialize::ttl")]
    ttl: std::time::Duration,
}

#[derive(Debug, Serialize)]
struct UpdateDomainRecord {
    r#type: RecordType,
    target: String,
    name: String,
}

/// A Linode domain record.
#[derive(Debug, Clone)]
pub struct Record {
    r#type: RecordType,
    name: String,
    target: String,
    id: RecordID,
}

impl Record {
    fn new(get: GetDomainRecord, domain: DomainID) -> Self {
        Self {
            r#type: get.r#type,
            name: get.name,
            target: get.target,
            id: RecordID::new(domain, get.id),
        }
    }

    /// The ID of the record.
    pub fn id(&self) -> RecordID {
        self.id
    }

    /// The name of the record.
    pub fn name(&self) -> &str {
        self.name.as_ref()
    }

    /// The subdomain of the record.
    pub fn subdomain(&self) -> SubDomain {
        self.name.as_str().into()
    }

    /// The target of the record.
    pub fn target(&self) -> &str {
        self.target.as_ref()
    }

    /// The target of the record as an IP address.
    pub fn addr(&self) -> Option<IpAddr> {
        self.target.parse::<IpAddr>().ok()
    }

    /// The type of the record.
    pub fn r#type(&self) -> &RecordType {
        &self.r#type
    }
}

/// A Linode domain.
#[derive(Debug, Clone, Deserialize)]
pub struct Domain {
    id: DomainID,

    #[serde(rename = "domain")]
    name: String,
}

impl Domain {
    /// The ID of the domain.
    pub fn id(&self) -> DomainID {
        self.id
    }

    /// The name of the domain.
    pub fn name(&self) -> &str {
        self.name.as_ref()
    }

    /// The domain name.
    pub fn domain(&self) -> &str {
        self.name.as_ref()
    }
}

impl fmt::Display for Domain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.id, self.name())
    }
}

/// The ID of a Linode domain.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Hash)]
pub struct DomainID(LinodeID);

impl fmt::Display for DomainID {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The ID of a Linode domain record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RecordID {
    domain: DomainID,
    record: LinodeID,
}

impl RecordID {
    fn new(domain: DomainID, record: LinodeID) -> Self {
        Self { domain, record }
    }

    /// The domain ID of the record.
    pub fn domain(&self) -> DomainID {
        self.domain
    }

    /// The record ID.
    pub fn id(&self) -> LinodeID {
        self.record
    }
}

impl fmt::Display for RecordID {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.record)
    }
}

/// The status of a Linode instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceStatus {
    /// The instance is running.
    Running,

    /// The instance is offline.
    Offline,

    /// The instance is booting.
    Booting,

    /// The instance is rebooting.
    Rebooting,

    /// The instance is shutting down.
    ShuttingDown,

    /// The instance is being provisioned.
    Provisioning,

    /// The instance is being deleted.
    Deleting,

    /// The instance is being migrated.
    Migrating,

    /// The instance is being rebuilt.
    Rebuilding,

    /// The instance is being cloned.
    Cloning,

    /// The instance is being restored from a backup.
    Restoring,

    /// The instance is stopped.
    Stopped,

    /// The instance is being resized.
    Resizing,

    /// The instance is busy with another operation.
    Busy,

    /// The instance is suspended for billing reasons.
    BillingSuspension,

    /// A status which this client does not know about.
    #[serde(other)]
    Unknown,
}

/// Deserialize an IPv6 address which may include a prefix length, as in `2600:3c01::1/128`.
///
/// The prefix length is checked, and then discarded.
fn deserialize_ipv6<'de, D>(deserializer: D) -> Result<Option<Ipv6Addr>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    let Some(value) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };

    let address = match value.split_once('/') {
        Some((address, prefix)) => {
            let valid_prefix = !prefix.is_empty()
                && prefix.bytes().all(|b| b.is_ascii_digit())
                && prefix.parse::<u8>().is_ok_and(|len| len <= 128);
            if !valid_prefix {
                return Err(D::Error::custom(format!(
                    "invalid IPv6 prefix length in {value:?}"
                )));
            }
            address
        }
        None => value.as_str(),
    };

    address
        .parse::<Ipv6Addr>()
        .map(Some)
        .map_err(|error| D::Error::custom(format!("invalid IPv6 address {value:?}: {error}")))
}

#[derive(Debug, Deserialize)]
struct GetInstance {
    id: LinodeID,
    #[serde(default, deserialize_with = "deserialize_ipv6")]
    ipv6: Option<Ipv6Addr>,
    ipv4: Vec<Ipv4Addr>,
    label: String,
    status: InstanceStatus,
    image: Option<String>,
}

/// A Linode instance.
#[derive(Debug, Clone)]
pub struct Instance {
    id: LinodeID,
    ipv6: Option<Ipv6Addr>,
    ipv4: Option<Ipv4Addr>,
    label: String,
    status: InstanceStatus,
    image: Option<String>,
}

impl Instance {
    fn new(instance: GetInstance) -> Self {
        Self {
            id: instance.id,
            ipv6: instance.ipv6,
            ipv4: instance.ipv4.iter().find(|i| !i.is_private()).copied(),
            label: instance.label,
            status: instance.status,
            image: instance.image,
        }
    }

    /// The ID of the instance.
    pub fn id(&self) -> LinodeID {
        self.id
    }

    /// The IPv6 address of the instance.
    pub fn ipv6(&self) -> Option<Ipv6Addr> {
        self.ipv6
    }

    /// The first public IPv4 address of the instance, if it has one.
    pub fn ipv4(&self) -> Option<Ipv4Addr> {
        self.ipv4
    }

    /// A custom label for the instance.
    pub fn label(&self) -> &str {
        self.label.as_ref()
    }

    /// The status of the instance.
    pub fn status(&self) -> InstanceStatus {
        self.status
    }

    /// The name of the image used to create the instance, if it was created from one.
    pub fn image(&self) -> Option<&str> {
        self.image.as_deref()
    }
}

#[cfg(test)]
mod instance_tests {
    use super::*;

    const INSTANCE_JSON: &str = r#"{
        "id": 123,
        "label": "web-1",
        "status": "running",
        "ipv4": ["172.16.0.5", "203.0.113.10"],
        "ipv6": "2600:3c01::f03c:91ff:fe00:1/64",
        "image": "linode/debian12",
        "type": "g6-nanode-1",
        "region": "us-east",
        "created": "2026-01-01T00:00:00",
        "updated": "2026-01-02T00:00:00",
        "specs": {"vcpus": 1, "memory": 1024},
        "alerts": {"cpu": 90},
        "tags": [],
        "group": null
    }"#;

    fn parse(json: &str) -> Result<GetInstance, serde_json::Error> {
        serde_json::from_str(json)
    }

    fn instance_with(fields: &str) -> String {
        format!(
            r#"{{"id": 1, "label": "x", "status": "running", "ipv4": ["203.0.113.1"], {fields}}}"#
        )
    }

    #[test]
    fn parses_realistic_instance_and_ignores_extra_fields() {
        let instance = Instance::new(parse(INSTANCE_JSON).unwrap());
        assert_eq!(instance.id(), LinodeID(123));
        assert_eq!(instance.label(), "web-1");
        assert_eq!(instance.status(), InstanceStatus::Running);
        assert_eq!(instance.image(), Some("linode/debian12"));
        assert_eq!(instance.ipv4(), Some(Ipv4Addr::new(203, 0, 113, 10)));
        assert_eq!(
            instance.ipv6(),
            Some("2600:3c01::f03c:91ff:fe00:1".parse().unwrap())
        );
    }

    #[test]
    fn ipv6_with_prefix_is_stripped() {
        let instance = parse(&instance_with(
            r#""ipv6": "2600:3c01::1/128", "image": null"#,
        ))
        .unwrap();
        assert_eq!(instance.ipv6, Some("2600:3c01::1".parse().unwrap()));
    }

    #[test]
    fn ipv6_bare_address() {
        let instance = parse(&instance_with(r#""ipv6": "2600:3c01::1", "image": null"#)).unwrap();
        assert_eq!(instance.ipv6, Some("2600:3c01::1".parse().unwrap()));
    }

    #[test]
    fn ipv6_null_or_missing() {
        let null = parse(&instance_with(r#""ipv6": null, "image": null"#)).unwrap();
        assert_eq!(null.ipv6, None);
        let missing = parse(&instance_with(r#""image": null"#)).unwrap();
        assert_eq!(missing.ipv6, None);
    }

    #[test]
    fn ipv6_prefix_boundaries_are_accepted() {
        for prefix in ["0", "128"] {
            let json = instance_with(&format!(r#""ipv6": "::1/{prefix}", "image": null"#));
            assert!(parse(&json).is_ok(), "prefix {prefix} should parse");
        }
    }

    #[test]
    fn malformed_ipv6_is_an_error() {
        for ipv6 in [
            r#""not-an-address""#,
            r#""2600:3c01::1/129""#,
            r#""2600:3c01::1/-1""#,
            r#""2600:3c01::1/abc""#,
            r#""2600:3c01::1/""#,
            r#""2600:3c01::1/1/1""#,
            r#""203.0.113.1/24""#,
        ] {
            let json = instance_with(&format!(r#""ipv6": {ipv6}, "image": null"#));
            assert!(parse(&json).is_err(), "{ipv6} should be a parse error");
        }
    }

    #[test]
    fn null_image_is_none() {
        let instance = Instance::new(parse(&instance_with(r#""image": null"#)).unwrap());
        assert_eq!(instance.image(), None);
    }

    #[test]
    fn private_only_ipv4_is_none() {
        let json = r#"{"id": 1, "label": "x", "status": "running",
            "ipv4": ["192.168.1.2", "10.0.0.4"], "ipv6": null, "image": null}"#;
        let instance = Instance::new(parse(json).unwrap());
        assert_eq!(instance.ipv4(), None);
    }

    #[test]
    fn empty_ipv4_is_none() {
        let json = r#"{"id": 1, "label": "x", "status": "running",
            "ipv4": [], "ipv6": null, "image": null}"#;
        let instance = Instance::new(parse(json).unwrap());
        assert_eq!(instance.ipv4(), None);
    }

    #[test]
    fn public_ipv4_after_private_is_chosen() {
        let json = r#"{"id": 1, "label": "x", "status": "running",
            "ipv4": ["192.168.1.2", "198.51.100.7", "203.0.113.9"], "ipv6": null, "image": null}"#;
        let instance = Instance::new(parse(json).unwrap());
        assert_eq!(instance.ipv4(), Some(Ipv4Addr::new(198, 51, 100, 7)));
    }

    #[test]
    fn new_statuses_parse() {
        let status_json = |status: &str| {
            format!(r#"{{"id": 1, "label": "x", "status": "{status}", "ipv4": [], "image": null}}"#)
        };
        let resizing = parse(&status_json("resizing")).unwrap();
        assert_eq!(resizing.status, InstanceStatus::Resizing);
        let invented = parse(&status_json("hibernating")).unwrap();
        assert_eq!(invented.status, InstanceStatus::Unknown);
    }

    #[test]
    fn page_with_one_of_each_parses() {
        let page = r#"{
            "data": [
                {"id": 1, "label": "a", "status": "running", "ipv4": ["203.0.113.1"],
                 "ipv6": "2600:3c01::1/128", "image": "linode/debian12"},
                {"id": 2, "label": "b", "status": "resizing", "ipv4": ["10.0.0.2"],
                 "ipv6": null, "image": null},
                {"id": 3, "label": "c", "status": "hibernating", "ipv4": [],
                 "ipv6": "2600:3c01::3", "image": null}
            ],
            "page": 1, "pages": 1, "results": 3
        }"#;
        let page: PaginatedData<GetInstance, Paginator> = serde_json::from_str(page).unwrap();
        let instances: Vec<Instance> = page.data.into_iter().map(Instance::new).collect();
        assert_eq!(instances.len(), 3);
        assert_eq!(instances[0].ipv6(), Some("2600:3c01::1".parse().unwrap()));
        assert_eq!(instances[1].status(), InstanceStatus::Resizing);
        assert_eq!(instances[1].ipv4(), None);
        assert_eq!(instances[2].status(), InstanceStatus::Unknown);
    }
}

mod serialize {

    /// TTL values in seconds which linode accepts.
    const TLL_VALUES: [u64; 12] = [
        300, 3600, 7200, 14400, 28800, 57600, 86400, 172800, 345600, 604800, 1209600, 2419200,
    ];

    pub(crate) fn ttl<S>(ttl: &std::time::Duration, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut ttl = ttl.as_secs();

        if !TLL_VALUES.contains(&ttl) {
            for candidate in &TLL_VALUES {
                if *candidate > ttl {
                    ttl = *candidate;
                    break;
                }
            }
        }

        serializer.serialize_u64(ttl)
    }
}

/// A paginator for paged Linode API responses.
#[derive(Debug, Clone, Deserialize)]
pub struct Paginator {
    page: usize,
    pages: usize,

    #[allow(unused)]
    results: usize,
}

impl api_client::PaginationInfo for Paginator {
    fn page(&self) -> Option<usize> {
        Some(self.page)
    }

    fn pages(&self) -> Option<usize> {
        Some(self.pages)
    }

    fn next(&self, mut req: http::Request<Body>) -> Option<http::Request<Body>> {
        if self.page < self.pages {
            {
                let url = req.uri_mut();
                *url = url
                    .clone()
                    .replace_query("page", &format!("{}", self.page + 1));
            }

            Some(req)
        } else {
            None
        }
    }
}

/// A paginated response from the Linode API.
pub type Paginated<T> = api_client::Paginated<BearerAuth, T, PaginatedData<T, Paginator>>;

#[cfg(test)]
#[allow(dead_code, clippy::diverging_sub_expression)]
mod tests {
    use super::*;

    static_assertions::assert_impl_all!(LinodeClient: Send, Sync);
    static_assertions::assert_impl_all!(LinodeError: Send, Sync);

    fn require_send<T: Send>(_t: &T) {}
    fn require_sync<T: Sync>(_t: &T) {}
    fn require_unpin<T: Unpin>(_t: &T) {}

    struct Invalid;

    trait AmbiguousIfSend<A> {
        fn some_item(&self) {}
    }
    impl<T: ?Sized> AmbiguousIfSend<()> for T {}
    impl<T: ?Sized + Send> AmbiguousIfSend<Invalid> for T {}

    trait AmbiguousIfSync<A> {
        fn some_item(&self) {}
    }
    impl<T: ?Sized> AmbiguousIfSync<()> for T {}
    impl<T: ?Sized + Sync> AmbiguousIfSync<Invalid> for T {}

    trait AmbiguousIfUnpin<A> {
        fn some_item(&self) {}
    }
    impl<T: ?Sized> AmbiguousIfUnpin<()> for T {}
    impl<T: ?Sized + Unpin> AmbiguousIfUnpin<Invalid> for T {}

    macro_rules! into_todo {
        ($typ:ty) => {{
            let x: $typ = todo!();
            x
        }};
    }

    macro_rules! async_assert_fn_send {
        (Send & $(!)?Sync & $(!)?Unpin, $value:expr) => {
            require_send(&$value);
        };
        (!Send & $(!)?Sync & $(!)?Unpin, $value:expr) => {
            AmbiguousIfSend::some_item(&$value);
        };
    }
    macro_rules! async_assert_fn_sync {
        ($(!)?Send & Sync & $(!)?Unpin, $value:expr) => {
            require_sync(&$value);
        };
        ($(!)?Send & !Sync & $(!)?Unpin, $value:expr) => {
            AmbiguousIfSync::some_item(&$value);
        };
    }
    macro_rules! async_assert_fn_unpin {
        ($(!)?Send & $(!)?Sync & Unpin, $value:expr) => {
            require_unpin(&$value);
        };
        ($(!)?Send & $(!)?Sync & !Unpin, $value:expr) => {
            AmbiguousIfUnpin::some_item(&$value);
        };
    }

    macro_rules! async_assert_fn {
        ($($f:ident $(< $($generic:ty),* > )? )::+($($arg:ty),*): $($tok:tt)*) => {
            #[allow(unreachable_code)]
            #[allow(unused_variables)]
            const _: fn() = || {
                let f = $($f $(::<$($generic),*>)? )::+( $( into_todo!($arg) ),* );
                async_assert_fn_send!($($tok)*, f);
                async_assert_fn_sync!($($tok)*, f);
                async_assert_fn_unpin!($($tok)*, f);
            };
        };
    }

    async_assert_fn!(LinodeClient::execute_and_deserialize<String>(_, _): Send & !Sync & !Unpin);
}

#[cfg(test)]
mod record_lookup_tests {
    use api_client::mock::MockService;
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    use super::*;

    const RECORDS: &str = "/v4/domains/1/records";

    fn client(mock: MockService) -> LinodeClient {
        // The mock routes on the path alone, and the paginator only adds a
        // `page` query, so send page N to its own path.
        let service = mock.map_request(|mut req: http::Request<Body>| {
            if let Some(page) = req.uri().query().and_then(|q| q.strip_prefix("page=")) {
                *req.uri_mut() = format!("http://localhost{RECORDS}/page-{page}")
                    .parse()
                    .unwrap();
            }
            req
        });

        LinodeClient {
            inner: ApiClient::new_with_inner_service(
                "http://localhost/v4/".parse().unwrap(),
                BearerAuth::new("token"),
                service,
            ),
        }
    }

    fn domain() -> Domain {
        serde_json::from_value(json!({ "id": 1, "domain": "example.com" })).unwrap()
    }

    fn record(id: usize, name: &str, kind: &str, target: &str) -> Value {
        json!({ "id": id, "type": kind, "name": name, "target": target, "ttl_sec": 3600 })
    }

    fn page(number: usize, pages: usize, records: Vec<Value>) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "data": records,
            "page": number,
            "pages": pages,
            "results": records.len(),
        }))
        .unwrap()
    }

    fn api_error() -> Vec<u8> {
        br#"{"errors":[{"reason":"internal failure"}]}"#.to_vec()
    }

    fn add(mock: &mut MockService, path: &str, status: http::StatusCode, body: Vec<u8>) {
        mock.add(path, status, http::HeaderMap::new(), body);
    }

    async fn lookup(mock: MockService) -> Result<Option<Record>> {
        client(mock)
            .get_linode_domain_record(&domain(), &RecordType::A, &SubDomain::from("www"))
            .await
    }

    #[tokio::test]
    async fn api_error_is_not_a_missing_record() {
        let mut mock = MockService::new();
        add(
            &mut mock,
            RECORDS,
            http::StatusCode::INTERNAL_SERVER_ERROR,
            api_error(),
        );

        assert!(lookup(mock).await.is_err());
    }

    #[tokio::test]
    async fn non_json_error_keeps_status_and_body() {
        let mut mock = MockService::new();
        add(
            &mut mock,
            "/v4/domains/1/",
            http::StatusCode::BAD_GATEWAY,
            b"<html>upstream down</html>".to_vec(),
        );

        let message = client(mock)
            .get_linode_domain_by_id(&domain().id())
            .await
            .unwrap_err()
            .to_string();
        assert!(message.contains("502 Bad Gateway"), "{message}");
        assert!(message.contains("<html>upstream down</html>"), "{message}");
    }

    #[tokio::test]
    async fn json_error_prints_status_once() {
        let mut mock = MockService::new();
        add(
            &mut mock,
            "/v4/domains/1/",
            http::StatusCode::INTERNAL_SERVER_ERROR,
            api_error(),
        );

        let message = client(mock)
            .get_linode_domain_by_id(&domain().id())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            message.contains("500 Internal Server Error API Errors"),
            "{message}"
        );
        assert!(!message.contains("500 500"), "{message}");
    }

    #[tokio::test]
    async fn unparsable_listing_is_not_a_missing_record() {
        let mut mock = MockService::new();
        add(
            &mut mock,
            RECORDS,
            http::StatusCode::OK,
            b"<html>not json</html>".to_vec(),
        );

        assert!(lookup(mock).await.is_err());
    }

    #[tokio::test]
    async fn listing_without_the_record_is_none() {
        let mut mock = MockService::new();
        add(
            &mut mock,
            RECORDS,
            http::StatusCode::OK,
            page(
                1,
                1,
                vec![
                    record(10, "mail", "A", "192.0.2.2"),
                    record(11, "www", "AAAA", "2001:db8::1"),
                ],
            ),
        );

        assert!(matches!(lookup(mock).await, Ok(None)));
    }

    #[tokio::test]
    async fn listing_with_the_record_is_some() {
        let mut mock = MockService::new();
        add(
            &mut mock,
            RECORDS,
            http::StatusCode::OK,
            page(1, 1, vec![record(12, "www", "A", "192.0.2.1")]),
        );

        let found = lookup(mock).await.unwrap().expect("record should be found");
        assert_eq!(found.id().id(), LinodeID(12));
        assert_eq!(found.target(), "192.0.2.1");
    }

    #[tokio::test]
    async fn error_on_a_later_page_is_not_a_missing_record() {
        let mut mock = MockService::new();
        add(
            &mut mock,
            RECORDS,
            http::StatusCode::OK,
            page(1, 2, vec![record(10, "mail", "A", "192.0.2.2")]),
        );
        add(
            &mut mock,
            &format!("{RECORDS}/page-2"),
            http::StatusCode::INTERNAL_SERVER_ERROR,
            api_error(),
        );

        assert!(lookup(mock).await.is_err());
    }

    #[tokio::test]
    async fn match_before_a_failing_page_is_returned_without_fetching_it() {
        let mut mock = MockService::new();
        add(
            &mut mock,
            RECORDS,
            http::StatusCode::OK,
            page(1, 2, vec![record(12, "www", "A", "192.0.2.1")]),
        );
        add(
            &mut mock,
            &format!("{RECORDS}/page-2"),
            http::StatusCode::INTERNAL_SERVER_ERROR,
            api_error(),
        );

        let found = lookup(mock).await.unwrap().expect("record should be found");
        assert_eq!(found.target(), "192.0.2.1");
    }
}
