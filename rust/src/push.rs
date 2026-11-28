use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use web_push::{
    ContentEncoding, HyperWebPushClient, PartialVapidSignatureBuilder, SubscriptionInfo,
    VapidSignatureBuilder, WebPushClient, WebPushError, WebPushMessageBuilder,
};

pub struct Sender {
    client: HyperWebPushClient,
    key: PartialVapidSignatureBuilder,
    subject: String,
}

pub enum Delivery {
    Delivered,
    Gone,
    NotFound,
    Failed,
    TimedOut,
}

impl Sender {
    pub fn new(public_key: &str, private_key: &str, subject: String) -> Result<Self, &'static str> {
        let key = VapidSignatureBuilder::from_base64_no_sub(private_key.trim_end_matches('='))
            .map_err(|_| "Invalid VAPID private key")?;
        if URL_SAFE_NO_PAD.encode(key.get_public_key()) != public_key.trim_end_matches('=') {
            return Err("The VAPID public and private keys do not match");
        }
        if !url::Url::parse(&subject).is_ok_and(|url| matches!(url.scheme(), "mailto" | "https")) {
            return Err("Invalid VAPID contact");
        }
        Ok(Self {
            client: HyperWebPushClient::new(),
            key,
            subject,
        })
    }

    pub async fn send(&self, subscription: serde_json::Value, payload: &[u8]) -> Delivery {
        let Ok(message) = self.message(subscription, payload) else {
            return Delivery::Failed;
        };
        match tokio::time::timeout(
            std::time::Duration::from_secs(15),
            self.client.send(message),
        )
        .await
        {
            Ok(Ok(())) => Delivery::Delivered,
            Ok(Err(WebPushError::EndpointNotFound(_))) => Delivery::NotFound,
            Ok(Err(WebPushError::EndpointNotValid(_))) => Delivery::Gone,
            Ok(Err(_)) => Delivery::Failed,
            Err(_) => Delivery::TimedOut,
        }
    }

    fn message(
        &self,
        subscription: serde_json::Value,
        payload: &[u8],
    ) -> Result<web_push::WebPushMessage, WebPushError> {
        let mut info: SubscriptionInfo =
            serde_json::from_value(subscription).map_err(|_| WebPushError::InvalidCryptoKeys)?;
        let endpoint = url::Url::parse(&info.endpoint).map_err(|_| WebPushError::InvalidUri)?;
        if endpoint.scheme() != "https" {
            return Err(WebPushError::InvalidUri);
        }
        let audience = endpoint.origin().ascii_serialization();
        info.endpoint = endpoint.to_string();
        info.keys
            .p256dh
            .truncate(info.keys.p256dh.trim_end_matches('=').len());
        info.keys
            .auth
            .truncate(info.keys.auth.trim_end_matches('=').len());
        let mut signature = self.key.clone().add_sub_info(&info);
        signature.add_claim("aud", audience);
        signature.add_claim("sub", self.subject.as_str());
        let mut message = WebPushMessageBuilder::new(&info);
        message.set_vapid_signature(signature.build()?);
        // Match the original Node Web Push client's retention policy.
        message.set_ttl(2_419_200);
        message.set_payload(ContentEncoding::Aes128Gcm, payload);
        message.build()
    }
}
