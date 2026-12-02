//! Cloud Code 账号套餐、分组额度与模型额度的原生合同

use super::{CloudCodeClient, client::control, failure::sent};
use gateway_core::error::{ProviderDiagnostic, ProviderError, ProviderErrorKind};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AccountInfo {
    #[serde(
        default,
        rename = "cloudaicompanionProject",
        deserialize_with = "project_id"
    )]
    pub(crate) project: String,
    pub(crate) paid_tier: Option<PaidTier>,
    pub(crate) current_tier: Option<Tier>,
    #[serde(default)]
    pub(crate) allowed_tiers: Vec<Tier>,
    #[serde(default)]
    pub(crate) ineligible_tiers: Vec<IneligibleTier>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IneligibleTier {
    #[serde(default)]
    pub(crate) tier_id: Option<String>,
    #[serde(default)]
    pub(crate) reason_code: Option<String>,
}

// Desktop 将 paidTier 投影为 userStatus.userTier，显示其中的 description
#[derive(Deserialize)]
pub(crate) struct PaidTier {
    #[serde(flatten)]
    pub(crate) tier: Tier,
    pub(crate) description: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Tier {
    #[serde(default, alias = "tierId")]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default, rename = "isDefault", skip_serializing)]
    pub(crate) is_default: bool,
    #[serde(
        default,
        rename = "availableCredits",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub(crate) available_credits: Vec<Credit>,
}

impl AccountInfo {
    pub(crate) fn default_allowed_tier(&self) -> Option<Tier> {
        self.allowed_tiers
            .iter()
            .find(|tier| tier.is_default)
            .cloned()
    }

    fn onboard_tier_id(&self) -> &str {
        self.allowed_tiers
            .iter()
            .find(|tier| tier.is_default)
            .map(|tier| tier.id.as_str())
            .filter(|id| !id.trim().is_empty())
            .unwrap_or("LEGACY")
    }

    fn ineligible_reasons(&self, tier_id: &str) -> Vec<&str> {
        self.ineligible_tiers
            .iter()
            .filter(|tier| tier.tier_id.as_deref().is_none_or(|id| id == tier_id))
            .filter_map(|tier| tier.reason_code.as_deref())
            .filter(|reason| !reason.trim().is_empty())
            .collect()
    }
}

// 免费或 Workspace 账号完成 onboarding 后可能不返回项目，使用共享的 Antigravity 消费项目
const FALLBACK_PROJECT: &str = "aicode-consumers";

pub(crate) const GOOGLE_ONE_AI: &str = "GOOGLE_ONE_AI";

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Credit {
    #[serde(default)]
    credit_type: serde_json::Value,
    #[serde(default)]
    credit_amount: serde_json::Value,
    #[serde(default)]
    minimum_credit_amount_for_usage: serde_json::Value,
}

impl Credit {
    pub(crate) fn is_google_one(&self) -> bool {
        self.credit_type == GOOGLE_ONE_AI || self.credit_type.as_u64() == Some(1)
    }
    // protobuf 的 int64 通常编码成十进制字符串
    fn amount(value: &serde_json::Value) -> Option<u64> {
        let amount = value.as_i64().or_else(|| value.as_str()?.parse().ok())?;
        u64::try_from(amount).ok()
    }
    pub(crate) fn balance(&self) -> Option<u64> {
        Self::amount(&self.credit_amount)
    }
    pub(crate) fn usable(&self) -> bool {
        let minimum = if self.minimum_credit_amount_for_usage.is_null() {
            Some(0)
        } else {
            Self::amount(&self.minimum_credit_amount_for_usage)
        };
        self.balance()
            .zip(minimum)
            .is_some_and(|(balance, minimum)| balance > 0 && balance >= minimum)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelQuota {
    pub(crate) remaining_fraction: Option<serde_json::Number>,
    pub(crate) reset_time: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct QuotaSummary {
    pub(crate) groups: Vec<QuotaGroup>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuotaGroup {
    #[serde(skip_serializing)]
    pub(crate) description: Option<String>,
    pub(crate) display_name: String,
    pub(crate) buckets: Vec<QuotaBucket>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuotaBucket {
    pub(crate) bucket_id: String,
    pub(crate) display_name: String,
    pub(crate) window: String,
    #[serde(flatten)]
    pub(crate) quota: ModelQuota,
}

impl CloudCodeClient {
    pub(crate) async fn account_info(&self, token: &str) -> Result<AccountInfo, ProviderError> {
        let mut info: AccountInfo = control(
            self.post("loadCodeAssist", token)
                .timeout(std::time::Duration::from_secs(15))
                .json(&json!({"metadata":{"ideType":"ANTIGRAVITY"}})),
            token,
        )
        .await?;
        if valid_project(&info.project) {
            return Ok(info);
        }
        let tier = info.onboard_tier_id().to_owned();
        let reasons = info.ineligible_reasons(&tier);
        if !reasons.is_empty() {
            return Err(sent(ProviderErrorKind::PermissionDenied).with_diagnostic(
                ProviderDiagnostic::new(format!(
                    "Google 未允许该账号使用 Antigravity：{}",
                    reasons.join(", ")
                )),
            ));
        }
        info.project = self
            .onboard_user(token, &tier)
            .await?
            .unwrap_or_else(|| FALLBACK_PROJECT.to_owned());
        Ok(info)
    }

    async fn onboard_user(
        &self,
        token: &str,
        tier_id: &str,
    ) -> Result<Option<String>, ProviderError> {
        for _ in 0..5 {
            let operation: OnboardUser = control(
                self.post("onboardUser", token)
                    .timeout(std::time::Duration::from_secs(15))
                    .json(&json!({
                        "tierId": tier_id,
                        "metadata": {
                            "ideType": "ANTIGRAVITY",
                            "platform": "PLATFORM_UNSPECIFIED",
                            "pluginType": "GEMINI"
                        }
                    })),
                token,
            )
            .await?;
            if operation.done {
                return Ok(operation
                    .project()
                    .filter(|project| valid_project(project))
                    .map(str::to_owned));
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        Err(sent(ProviderErrorKind::Timeout))
    }

    pub(crate) async fn quota_summary(
        &self,
        token: &str,
        project: &str,
    ) -> Result<QuotaSummary, ProviderError> {
        control(
            self.post("retrieveUserQuotaSummary", token)
                .timeout(std::time::Duration::from_secs(15))
                .json(&json!({"project":project})),
            token,
        )
        .await
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OnboardUser {
    #[serde(default)]
    done: bool,
    #[serde(default)]
    response: Option<OnboardResponse>,
}

impl OnboardUser {
    fn project(&self) -> Option<&str> {
        self.response
            .as_ref()
            .map(|response| response.cloudaicompanion_project.as_str())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OnboardResponse {
    #[serde(default, deserialize_with = "project_id")]
    cloudaicompanion_project: String,
}

fn project_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(
        match Option::<serde_json::Value>::deserialize(deserializer)? {
            Some(serde_json::Value::String(id)) => id,
            Some(serde_json::Value::Object(project)) => project
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            _ => String::new(),
        },
    )
}

fn valid_project(project: &str) -> bool {
    !project.trim().is_empty() && project.len() <= 255 && !project.chars().any(char::is_control)
}
