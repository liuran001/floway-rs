//! What the models would cost by the token, to value a subscription by. Port of
//! `upstreams/chatgpt/runtime/src/pricing.ts`.
//! <https://developers.openai.com/api/docs/pricing>

use floway_pricing::{BillingMetric, ModelPricing, token_pricing_entry};
use serde_json::{Map, Value, json};

use BillingMetric::{
    InputCacheReadTokens as CacheRead, InputCacheWriteTokens as CacheWrite, InputTokens as Input,
    OutputTokens as Output,
};
use Tier::{Flex, Priority, Standard, Ultrafast};

#[derive(Clone, Copy)]
enum Tier {
    Standard,
    Flex,
    Priority,
    Ultrafast,
}

/// Whether the rates are those of the whole request once its input has more
/// than 272,000 tokens.
const LONG: bool = true;
const ANY: bool = false;

/// Dollars per million tokens: of input, of cache reads, of cache writes, for
/// which some models have no rate of their own, and of output.
type Rates = [&'static str; 4];
type Lanes = &'static [(Tier, bool, Rates)];

#[rustfmt::skip]
const GPT_5_4: Lanes = &[
    (Standard, ANY, ["2.5", "0.25", "", "15"]),
    (Flex, ANY, ["1.25", "0.13", "", "7.5"]),
    (Priority, ANY, ["5", "0.5", "", "30"]),
    // The rate of long contexts. None is published together with a tier, so
    // such a request costs the standard rates.
    // https://web.archive.org/web/20260709205359/https://platform.openai.com/docs/pricing
    (Standard, LONG, ["5", "0.5", "", "22.5"]),
];

/// `CHATGPT_MODEL_PRICING`.
#[rustfmt::skip]
const PRICING: &[(&str, Lanes)] = &[
    // GPT-6.3 Astra launched on 2026-12-11 in Codex and the API; ChatGPT's
    // `/codex/models` catalog was not probed before pricing it. OpenAI matches
    // GPT-6.2 Astra's Standard and Fast (`priority`) rates across both context
    // bands (repricing the whole request above 272k input tokens), and explicitly
    // omits both Flex and Ultrafast for this model, so those selectors fall back
    // to Base. Audio inputs bill at the Standard input / cached-input rates
    // (OpenAI counts 20 input tokens/sec inclusive of the 2x audio multiplier)
    // within the normal input token counters. Cache writes use the 30-minute
    // retention rate; the 12-hour write has no billing metric.
    // https://developers.openai.com/api/docs/models/gpt-6.3-astra
    // https://developers.openai.com/api/docs/pricing
    // https://github.com/openai/codex/blob/58a34cdec07973026e933ce8ee6d436df11d22b9/codex-rs/models-manager/models.json
    // https://github.com/anomalyco/models.dev/blob/b73d94632480f2819a9c61cf9e62751a1480e369/providers/openai/models/gpt-6.3-astra.toml
    ("gpt-6.3-astra", &[
        (Standard, ANY, ["8", "0.4", "10", "40"]),
        (Standard, LONG, ["16", "0.8", "20", "60"]),
        (Priority, ANY, ["16", "0.8", "20", "80"]),
        (Priority, LONG, ["32", "1.6", "40", "120"]),
    ]),
    // GPT-6.2 Astra and Sol launched on 2026-11-17 in Codex and the API; this
    // account's `/codex/models` catalog was not probed before they were priced.
    // OpenAI's cards fix every lane a Codex request can name: Standard, Fast
    // mode at 2x (recorded under `priority`, the id the Codex catalog selects
    // on), and Ultrafast, which Codex sends as `service_tier: "ultrafast"` and
    // which the Pro plans can use on these models. Each lane reprices the whole
    // request above 272k input tokens. Ultrafast is at its promotional 3x of
    // Standard through 2027-02-28 and becomes 6x on 2027-03-01 (Pacific time);
    // recheck both entries then. OpenAI publishes no Flex rate for either
    // model, so a `flex` selector resolves to Base. Cache writes use the
    // 30-minute retention rate; the 12-hour write has no billing metric.
    // https://developers.openai.com/api/docs/models/gpt-6.2-astra
    // https://developers.openai.com/api/docs/models/gpt-6.2-sol
    // https://developers.openai.com/api/docs/pricing
    // https://developers.openai.com/api/docs/guides/ultrafast-mode
    // https://learn.chatgpt.com/docs/whats-new/gpt-62-astra-sol
    // https://github.com/openai/codex/blob/c08843a5bd16de5524129b2f4270490447991984/codex-rs/core/src/session/model_catalog_settings.rs#L65-L70
    // https://github.com/anomalyco/models.dev/blob/2dbda9a2febeb5f62e116729ea0288ca75230129/providers/openai/models/gpt-6.2-astra.toml
    // https://github.com/anomalyco/models.dev/blob/2dbda9a2febeb5f62e116729ea0288ca75230129/providers/openai/models/gpt-6.2-sol.toml
    ("gpt-6.2-astra", &[
        (Standard, ANY, ["8", "0.4", "10", "40"]),
        (Standard, LONG, ["16", "0.8", "20", "60"]),
        (Priority, ANY, ["16", "0.8", "20", "80"]),
        (Priority, LONG, ["32", "1.6", "40", "120"]),
        (Ultrafast, ANY, ["24", "1.2", "30", "120"]),
        (Ultrafast, LONG, ["48", "2.4", "60", "180"]),
    ]),
    ("gpt-6.2-sol", &[
        (Standard, ANY, ["2", "0.1", "2.5", "10"]),
        (Standard, LONG, ["4", "0.2", "5", "15"]),
        (Priority, ANY, ["4", "0.2", "5", "20"]),
        (Priority, LONG, ["8", "0.4", "10", "30"]),
        (Ultrafast, ANY, ["6", "0.3", "7.5", "30"]),
        (Ultrafast, LONG, ["12", "0.6", "15", "45"]),
    ]),
    // Codex exposes this slug through its own model catalog. Its notional API
    // rate has a lower cached-input price than GPT-6 Sol, including in the
    // whole-request long-context band. Fast mode uses the `priority` wire tier.
    // https://developers.openai.com/api/docs/models/gpt-6.1-sol
    // https://github.com/openai/codex/blob/b1e72963c3b71a9265a551e54beff078384efed9/codex-rs/models-manager/models.json
    ("gpt-6.1-sol", &[
        (Standard, ANY, ["2", "0.1", "2.5", "10"]),
        (Standard, LONG, ["4", "0.2", "5", "15"]),
        (Priority, ANY, ["4", "0.2", "5", "20"]),
        (Priority, LONG, ["8", "0.4", "10", "30"]),
        (Flex, ANY, ["1", "0.05", "1.25", "5"]),
        (Flex, LONG, ["2", "0.1", "2.5", "7.5"]),
    ]),
    // GPT-6.1 Terra lists at half of GPT-6.1 Sol's rates across every lane. The
    // Codex catalog advertises a Fast lane for it, so the `priority` pair is
    // reachable; OpenAI publishes no Ultrafast column for this model, and the
    // catalog carries no service tier for it either.
    // https://developers.openai.com/api/docs/models/gpt-6.1-terra
    // https://developers.openai.com/api/docs/pricing
    // https://github.com/openai/codex/blob/rust-v0.166.0/codex-rs/models-manager/models.json
    // https://github.com/anomalyco/models.dev/blob/main/providers/openai/models/gpt-6.1-terra.toml
    ("gpt-6.1-terra", &[
        (Standard, ANY, ["1", "0.05", "1.25", "5"]),
        (Standard, LONG, ["2", "0.1", "2.5", "7.5"]),
        (Priority, ANY, ["2", "0.1", "2.5", "10"]),
        (Priority, LONG, ["4", "0.2", "5", "15"]),
        (Flex, ANY, ["0.5", "0.025", "0.625", "2.5"]),
        (Flex, LONG, ["1", "0.05", "1.25", "3.75"]),
    ]),
    // Daybreak Blue and Red are access programs rather than models of their own:
    // OpenAI bills the request against the underlying model, and tells callers to
    // select the program through `access_programs.cyber`. Their Codex slugs are
    // therefore priced as the models they resolve to — Blue as GPT-5.6 Sol, Red
    // as GPT-5.6 Cyber. Both catalogs agree, LiteLLM included.
    //
    // Neither slug advertises a service tier, so this table also omits the Fast
    // lane its underlying models sell elsewhere; a priority selector on either
    // id would name a lane Copilot-style catalogs never publish here.
    // https://developers.openai.com/api/docs/guides/daybreak
    // https://developers.openai.com/api/docs/pricing
    // https://github.com/openai/codex/blob/rust-v0.166.0/codex-rs/models-manager/models.json
    // https://github.com/anomalyco/models.dev/blob/main/providers/openai/models/gpt-daybreak-blue-latest.toml
    // https://github.com/BerriAI/litellm/blob/main/model_prices_and_context_window.json
    ("gpt-daybreak-blue-latest", &[
        (Standard, ANY, ["4", "0.4", "5", "20"]),
        (Standard, LONG, ["8", "0.8", "10", "30"]),
    ]),
    // GPT-5.6 Cyber publishes one band only: OpenAI's cyber table leaves the
    // long-context column empty, unlike the mainline cards that reprice above
    // 272k.
    // https://developers.openai.com/api/docs/models/gpt-5.6-cyber
    // https://developers.openai.com/api/docs/pricing
    // https://github.com/anomalyco/models.dev/blob/main/providers/openai/models/gpt-daybreak-red-latest.toml
    ("gpt-daybreak-red-latest", &[
        (Standard, ANY, ["12.5", "1.25", "15.625", "75"]),
    ]),
    // Announced on 2026-09-03 and rolling out first to enterprises in OpenAI's
    // Trusted Access Program; broader API and subscription access is coming in
    // the following days. The public model card already fixes the id, limits and
    // all six rate coordinates, so the notional table can price it before this
    // account's `/codex/models` catalog starts returning it. There is no
    // models.dev row to cross-check yet; OpenAI's Python SDK independently
    // recognizes the exact `gpt-6-astra` id.
    // https://developers.openai.com/api/docs/models/gpt-6-astra
    // https://openai.com/index/gpt-6-astra/
    // https://github.com/openai/openai-python/blob/3cc8d784ad05f75a265012ee86638adaf93d8bf2/src/openai/types/shared/chat_model.py
    ("gpt-6-astra", &[
        (Standard, ANY, ["10", "1", "12.5", "50"]),
        (Standard, LONG, ["20", "2", "25", "75"]),
        (Priority, ANY, ["20", "2", "25", "100"]),
        (Priority, LONG, ["40", "4", "50", "150"]),
        (Flex, ANY, ["5", "0.5", "6.25", "25"]),
        (Flex, LONG, ["10", "1", "12.5", "37.5"]),
    ]),
    // The remote Codex catalog gates GPT-6 Sol and Luna at client version
    // 0.155.0. OpenAI's public card supplies the complete Standard, Flex, and
    // Fast mode grid in both context bands; Codex reports Fast mode under the
    // legacy `priority` selector used by the billing path.
    // https://developers.openai.com/api/docs/pricing
    // https://github.com/openai/codex/blob/49e95cc73f4eb2999b1d14f863c009168df6122b/codex-rs/models-manager/models.json
    // https://github.com/anomalyco/models.dev/blob/67cb71f2b5ea59a6d076a70a509cdbe663e152c7/providers/openai/models/gpt-6-sol.toml
    // https://github.com/anomalyco/models.dev/blob/67cb71f2b5ea59a6d076a70a509cdbe663e152c7/providers/openai/models/gpt-6-luna.toml
    ("gpt-6-sol", &[
        (Standard, ANY, ["2", "0.2", "2.5", "10"]),
        (Standard, LONG, ["4", "0.4", "5", "15"]),
        (Priority, ANY, ["4", "0.4", "5", "20"]),
        (Priority, LONG, ["8", "0.8", "10", "30"]),
        (Flex, ANY, ["1", "0.1", "1.25", "5"]),
        (Flex, LONG, ["2", "0.2", "2.5", "7.5"]),
    ]),
    ("gpt-6-luna", &[
        (Standard, ANY, ["0.1", "0.01", "0.125", "0.5"]),
        (Standard, LONG, ["0.2", "0.02", "0.25", "0.75"]),
        (Priority, ANY, ["0.2", "0.02", "0.25", "1"]),
        (Priority, LONG, ["0.4", "0.04", "0.5", "1.5"]),
        (Flex, ANY, ["0.05", "0.005", "0.0625", "0.25"]),
        (Flex, LONG, ["0.1", "0.01", "0.125", "0.375"]),
    ]),
    // The GPT-5.6 family, refreshed from OpenAI's current card — the values
    // these replace were the launch rates, since cut across the board and by a
    // factor of five on Luna. OpenAI now publishes all four columns (standard,
    // flex, batch, fast mode) in both context bands, so the priority-long
    // combination that used to be deliberately absent is present here; flex
    // and batch quote the same numbers, and the entries carry the `flex`
    // coordinate because that is the one Codex can ask for. Priority is
    // recorded under its `priority` spelling even though OpenAI renamed the
    // lane to Fast mode on 2026-07-30, because `priority` is what responses
    // report back and therefore what billing selects on.
    // https://platform.openai.com/docs/pricing
    // https://github.com/sst/models.dev/blob/0b2318a699fb140b7e568228e05d3212c9f095dc/providers/openai/models/gpt-5.6-sol.toml
    // https://github.com/openai/codex/blob/d2d00b6632dc991aa4471db0529773029cae5d68/codex-rs/models-manager/models.json
    ("gpt-5.6-sol", &[
        (Standard, ANY, ["4", "0.4", "5", "20"]),
        (Standard, LONG, ["8", "0.8", "10", "30"]),
        (Priority, ANY, ["8", "0.8", "10", "40"]),
        (Priority, LONG, ["16", "1.6", "20", "60"]),
        (Flex, ANY, ["2", "0.2", "2.5", "10"]),
        (Flex, LONG, ["4", "0.4", "5", "15"]),
    ]),
    ("gpt-5.6-terra", &[
        (Standard, ANY, ["2", "0.2", "2.5", "12"]),
        (Standard, LONG, ["4", "0.4", "5", "18"]),
        (Priority, ANY, ["4", "0.4", "5", "24"]),
        (Priority, LONG, ["8", "0.8", "10", "36"]),
        (Flex, ANY, ["1", "0.1", "1.25", "6"]),
        (Flex, LONG, ["2", "0.2", "2.5", "9"]),
    ]),
    ("gpt-5.6-luna", &[
        (Standard, ANY, ["0.2", "0.02", "0.25", "1.2"]),
        (Standard, LONG, ["0.4", "0.04", "0.5", "1.8"]),
        (Priority, ANY, ["0.4", "0.04", "0.5", "2.4"]),
        (Priority, LONG, ["0.8", "0.08", "1", "3.6"]),
        (Flex, ANY, ["0.1", "0.01", "0.125", "0.6"]),
        (Flex, LONG, ["0.2", "0.02", "0.25", "0.9"]),
    ]),
    // Codex's own model, absent from this table until now. OpenAI lists it in
    // the specialized-models card with a Fast mode column at double the
    // standard rates and no long-context band.
    // https://platform.openai.com/docs/pricing
    ("gpt-5.3-codex", &[
        (Standard, ANY, ["1.75", "0.175", "", "14"]),
        (Priority, ANY, ["3.5", "0.35", "", "28"]),
    ]),
    ("gpt-5.5", &[
        (Standard, ANY, ["5", "0.5", "", "30"]),
        (Flex, ANY, ["2.5", "0.25", "", "15"]),
        (Priority, ANY, ["12.5", "1.25", "", "75"]),
    ]),
    ("gpt-5.4", GPT_5_4),
    ("gpt-5.4-mini", &[
        (Standard, ANY, ["0.75", "0.075", "", "4.5"]),
        (Flex, ANY, ["0.375", "0.0375", "", "2.25"]),
        (Priority, ANY, ["1.5", "0.15", "", "9"]),
    ]),
    // No public price surface; notional clone of gpt-5.4.
    ("codex-auto-review", GPT_5_4),
];

/// `pricingForChatGPTPublicModelId`.
pub fn pricing_for_public_model(id: &str) -> Option<ModelPricing> {
    let (_, lanes) = PRICING.iter().find(|(own, _)| *own == id)?;
    let entry = |(tier, is_long, rates): &(Tier, bool, Rates)| {
        let rates = [Input, CacheRead, CacheWrite, Output].into_iter().zip(*rates);
        let rates: Vec<_> = rates.filter(|(_, rate)| !rate.is_empty()).collect();
        let mut selector = Map::new();
        let tier = match tier {
            Standard => None,
            Flex => Some("flex"),
            Priority => Some("priority"),
            Ultrafast => Some("ultrafast"),
        };
        if let Some(tier) = tier {
            selector.insert("serviceTier".to_owned(), tier.into());
        }
        if *is_long {
            let above = json!({ "operator": "gt", "value": 272_000 });
            selector.insert("inputTokens".to_owned(), above);
        }
        let selector = (!selector.is_empty()).then_some(Value::Object(selector));
        token_pricing_entry(&rates, selector).expect("published rates are well formed")
    };
    let entries = lanes.iter().map(entry).collect();
    Some(ModelPricing { entries })
}

/// `GPT_IMAGE_2_PRICING`. Cached input has the rate of cached text, as answers
/// do not tell of which kind it was.
/// <https://developers.openai.com/api/docs/pricing#image-generation>
pub fn gpt_image_2_pricing() -> ModelPricing {
    let rates = [
        (Input, "5"),
        (CacheRead, "1.25"),
        (BillingMetric::InputImageTokens, "8"),
        (BillingMetric::OutputImageTokens, "30"),
    ];
    let entry = token_pricing_entry(&rates, None).expect("published rates are well formed");
    ModelPricing { entries: vec![entry] }
}
