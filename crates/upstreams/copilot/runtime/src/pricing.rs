//! What Copilot's models cost at their vendors. Port of
//! `upstreams/copilot/runtime/src/pricing.ts`.
//!
//! Told by the id that clients see, such as `claude-opus-4-7`, which all lanes
//! of a model have in common.
//!
//! <https://docs.github.com/en/copilot/reference/copilot-billing/models-and-pricing>

use floway_pricing::{BillingMetric, ModelPricing, token_pricing_entry};
use serde_json::{Map, Value, json};

use Band::{Any, From, Over};
use BillingMetric::{
    InputCacheReadTokens as CacheRead, InputCacheWriteTokens as CacheWrite, InputTokens as Input,
    OutputTokens as Output,
};
use Tier::{Fast, Priority, Standard};

#[derive(Clone, Copy)]
enum Tier {
    Standard,
    Fast,
    Priority,
}

/// How many tokens of input make the rates those of the whole request.
#[derive(Clone, Copy)]
enum Band {
    Any,
    Over(u32),
    From(u32),
}

/// Dollars per million tokens: of input, of cache reads, of cache writes, and
/// of output. Empty where there is no rate.
type Rates = [&'static str; 4];
type Lanes = &'static [(Tier, Band, Rates)];

/// `COPILOT_MODEL_PRICING`. In a name, `#` is any digit, and `*` at the end is
/// anything. The first that matches counts.
#[rustfmt::skip]
const PRICING: &[(&[&str], Lanes)] = &[
    (&["claude-opus-4-5"], &[(Standard, Any, ["5", "0.5", "6.25", "25"])]),
    // Anthropic public Fast Mode pricing is 6× base for Opus 4.6 / 4.7.
    // https://docs.claude.com/en/build-with-claude/fast-mode
    (&["claude-opus-4-6", "claude-opus-4-7"], &[
        (Standard, Any, ["5", "0.5", "6.25", "25"]),
        (Fast, Any, ["30", "3", "37.5", "150"]),
    ]),
    (&["claude-opus-4-8"], &[
        (Standard, Any, ["5", "0.5", "6.25", "25"]),
        (Fast, Any, ["10", "1", "12.5", "50"]),
    ]),
    // Opus 5 lists at Opus 4.8 rates; Copilot bills it at provider API list price.
    // https://github.blog/changelog/2026-07-24-claude-opus-5-is-now-available-in-github-copilot/
    (&["claude-opus-5"], &[
        (Standard, Any, ["5", "0.5", "6.25", "25"]),
        (Fast, Any, ["10", "1", "12.5", "50"]),
    ]),
    // Copilot's public billing card exposes only the base Opus 5.5 lane. The
    // Claude API offers Fast mode, but the Copilot provider activates a lane
    // only when GitHub publishes a matching raw `-fast` sibling.
    // https://github.blog/changelog/2026-09-22-claude-opus-5-5-is-now-available-in-github-copilot
    // https://docs.github.com/en/copilot/reference/copilot-billing/models-and-pricing
    // https://platform.claude.com/docs/en/models/opus-5-5/overview
    (&["claude-opus-5-5"], &[(Standard, Any, ["4", "0.2", "5", "20"])]),
    // Opus 5.6 launched on 2026-12-21 at Opus 5.5's $4/$20 standard rates with
    // 0.05× cache reads and no Fast mode on the first-party Claude API; Copilot
    // publishes no `-fast` sibling either, so keep this entry Base-only.
    // https://platform.claude.com/docs/en/models/opus-5-6/overview
    // https://platform.claude.com/docs/en/about-claude/pricing
    // https://github.com/anomalyco/models.dev/blob/d4b479899b1bfde691cea9a4e0fd2fc66556a85f/providers/anthropic/models/claude-opus-5-6.toml
    (&["claude-opus-5-6"], &[(Standard, Any, ["4", "0.2", "5", "20"])]),
    // Sonnet 5.6 launched on 2026-12-21 at Sonnet 5.5's $2/$10 standard rates
    // with 0.05× cache reads and no Fast mode.
    // https://platform.claude.com/docs/en/models/sonnet-5-6/overview
    // https://platform.claude.com/docs/en/about-claude/pricing
    // https://github.com/anomalyco/models.dev/blob/823c1309e6884685f36acbb410d640e1a666b5c7/providers/anthropic/models/claude-sonnet-5-6.toml
    (&["claude-sonnet-5-6"], &[(Standard, Any, ["2", "0.1", "2.5", "10"])]),
    // GitHub lists Sonnet 5.5 at Anthropic's standard rates, with no separate
    // Fast lane. The live Copilot catalog already exposes this exact public id.
    // https://docs.github.com/en/copilot/reference/copilot-billing/models-and-pricing
    // https://platform.claude.com/docs/en/models/sonnet-5-5/overview
    (&["claude-sonnet-5-5"], &[(Standard, Any, ["2", "0.1", "2.5", "10"])]),
    (&["claude-sonnet-5"], &[(Standard, Any, ["2", "0.2", "2.5", "10"])]),
    (&["claude-sonnet-4", "claude-sonnet-4-5", "claude-sonnet-4-6"], &[(Standard, Any, ["3", "0.3", "3.75", "15"])]),
    // GitHub bills Haiku 5.5 at Anthropic's provider list price, with the whole
    // request entering the long-context band above 100,000 input tokens.
    // https://github.blog/changelog/2026-10-07-claude-haiku-5-5-in-github-copilot/
    // https://docs.github.com/en/copilot/reference/copilot-billing/models-and-pricing
    // https://platform.claude.com/docs/en/models/haiku-5-5/overview
    (&["claude-haiku-5-5"], &[
        (Standard, Any, ["0.1", "0.01", "0.125", "0.5"]),
        (Standard, Over(100_000), ["0.5", "0.05", "0.625", "2.5"]),
    ]),
    (&["claude-haiku-4-5"], &[(Standard, Any, ["1", "0.1", "1.25", "5"])]),
    // Copilot's billing card lists Fable 5.2 GA at Anthropic's standard $8/$40
    // rates with 0.025× cache reads and no separate Fast lane.
    // https://docs.github.com/en/copilot/reference/copilot-billing/models-and-pricing
    // https://platform.claude.com/docs/en/models/fable-5-2/overview
    (&["claude-fable-5-2"], &[(Standard, Any, ["8", "0.2", "10", "40"])]),
    // Fable 5.1 keeps Fable 5's input/output rates and cuts cache reads to
    // 0.025×. GitHub lists no separate Fast lane.
    // https://github.blog/changelog/2026-09-01-claude-fable-5-1-generally-available-in-github-copilot
    // https://docs.github.com/en/copilot/reference/copilot-billing/models-and-pricing
    // https://platform.claude.com/docs/en/models/fable-5-1/overview
    (&["claude-fable-5-1"], &[(Standard, Any, ["10", "0.25", "12.5", "50"])]),
    // GPT-6.3 Astra reached GitHub Copilot GA on 2026-12-11, billed at provider
    // list pricing under usage-based billing. Gradual rollout had not reached
    // the probed enterprise Copilot catalog yet (`gpt-6.3-astra` was absent from
    // `/models` and answered `model_not_supported` on `/responses`), so this
    // entry carries OpenAI's published Standard and Fast (`priority`) rates
    // across both context bands — matching how Copilot bills every GPT-6 model
    // (e.g. `gpt-6.2-astra` quotes the exact same 800/40/1000/4000 and
    // 1600/80/2000/6000 credits/1M bands). The Fast pair becomes reachable only
    // once Copilot publishes a `-fast` raw sibling; OpenAI publishes neither Flex
    // nor Ultrafast for GPT-6.3 Astra. Audio inputs bill at the Standard input /
    // cached-input rates within the normal input token counters.
    // https://github.blog/changelog/2026-12-11-gpt-6-3-astra-in-github-copilot/
    // https://developers.openai.com/api/docs/models/gpt-6.3-astra
    // https://developers.openai.com/api/docs/pricing
    // https://docs.github.com/en/copilot/reference/copilot-billing/models-and-pricing
    // https://github.com/anomalyco/models.dev/blob/b73d94632480f2819a9c61cf9e62751a1480e369/providers/openai/models/gpt-6.3-astra.toml
    (&["gpt-6.3-astra"], &[
        (Standard, Any, ["8", "0.4", "10", "40"]),
        (Standard, Over(272_000), ["16", "0.8", "20", "60"]),
        (Priority, Any, ["16", "0.8", "20", "80"]),
        (Priority, Over(272_000), ["32", "1.6", "40", "120"]),
    ]),
    // GPT-6.2 Astra and Sol launched on 2026-11-17, and neither GitHub's
    // changelog nor its pricing reference listed them yet when these entries
    // were written; no Copilot catalog was probed. They therefore carry OpenAI's
    // API rates, the basis GitHub has billed every GPT-6 model at, in both
    // context bands. The Fast pair becomes reachable only once Copilot publishes
    // the conventional `-fast` raw siblings. Ultrafast is left out: Copilot
    // carries per-request lanes in raw-id suffixes and rejects `service_tier` on
    // `/responses`, so no Copilot request can select it.
    // https://developers.openai.com/api/docs/models/gpt-6.2-astra
    // https://developers.openai.com/api/docs/models/gpt-6.2-sol
    // https://developers.openai.com/api/docs/pricing
    // https://docs.github.com/en/copilot/reference/copilot-billing/models-and-pricing
    (&["gpt-6.2-astra"], &[
        (Standard, Any, ["8", "0.4", "10", "40"]),
        (Standard, Over(272_000), ["16", "0.8", "20", "60"]),
        (Priority, Any, ["16", "0.8", "20", "80"]),
        (Priority, Over(272_000), ["32", "1.6", "40", "120"]),
    ]),
    (&["gpt-6.2-sol"], &[
        (Standard, Any, ["2", "0.1", "2.5", "10"]),
        (Standard, Over(272_000), ["4", "0.2", "5", "15"]),
        (Priority, Any, ["4", "0.2", "5", "20"]),
        (Priority, Over(272_000), ["8", "0.4", "10", "30"]),
    ]),
    // Keep the API-equivalent rates ready for Copilot's eventual catalog entry.
    // A Fast lane becomes selectable only if Copilot publishes a `-fast` sibling;
    // until then these priority selectors cannot be reached through the catalog.
    // https://developers.openai.com/api/docs/models/gpt-6.1-sol
    // https://docs.github.com/en/copilot/reference/ai-models/supported-models
    (&["gpt-6.1-sol"], &[
        (Standard, Any, ["2", "0.1", "2.5", "10"]),
        (Standard, Over(272_000), ["4", "0.2", "5", "15"]),
        (Priority, Any, ["4", "0.2", "5", "20"]),
        (Priority, Over(272_000), ["8", "0.4", "10", "30"]),
    ]),
    // GPT-6.1 Terra reached Copilot's catalog with OpenAI's standard and
    // long-context bands quoted in credits, and no `-fast` sibling, so the
    // accelerated lane the vendor sells stays out of this table the same way the
    // base-only Opus 5.5 row keeps its Fast mode out.
    // https://docs.github.com/en/copilot/reference/copilot-billing/models-and-pricing
    // https://developers.openai.com/api/docs/models/gpt-6.1-terra
    // https://developers.openai.com/api/docs/pricing
    (&["gpt-6.1-terra"], &[
        (Standard, Any, ["1", "0.05", "1.25", "5"]),
        (Standard, Over(272_000), ["2", "0.1", "2.5", "7.5"]),
    ]),
    // Two Copilot accounts began returning GPT-6 Astra on 2026-09-05 and served
    // a real `/responses` request as `model: "gpt-6-astra"` with
    // `service_tier: "default"`. Their catalogs quote exactly OpenAI's standard
    // short/long rates and publish no sibling raw variant, so Copilot gets those
    // two bands only — adding the priority or flex lanes here would claim a
    // GitHub path neither catalog exposes. models.dev has no Astra row yet.
    // https://developers.openai.com/api/docs/models/gpt-6-astra
    // https://openai.com/index/gpt-6-astra/
    (&["gpt-6-astra"], &[
        (Standard, Any, ["10", "1", "12.5", "50"]),
        (Standard, Over(272_000), ["20", "2", "25", "75"]),
    ]),
    // Copilot already publishes the base GPT-6 Sol and Luna ids. OpenAI's
    // public card prices their accelerated lane at exactly 2x Standard, in both
    // context bands. Keep that lane ready before GitHub adds the conventional
    // `-fast` raw siblings: until then no request can select these entries, and
    // once the siblings appear the existing variant merger will expose them as
    // `service_tier: "priority"` on the public base model.
    // https://github.blog/changelog/2026-09-22-openais-gpt-6-sol-and-gpt-6-luna-now-available
    // https://docs.github.com/en/copilot/reference/copilot-billing/models-and-pricing
    // https://developers.openai.com/api/docs/pricing
    // https://github.com/anomalyco/models.dev/blob/67cb71f2b5ea59a6d076a70a509cdbe663e152c7/providers/openai/models/gpt-6-sol.toml
    // https://github.com/anomalyco/models.dev/blob/67cb71f2b5ea59a6d076a70a509cdbe663e152c7/providers/openai/models/gpt-6-luna.toml
    (&["gpt-6-sol"], &[
        (Standard, Any, ["2", "0.2", "2.5", "10"]),
        (Standard, Over(272_000), ["4", "0.4", "5", "15"]),
        (Priority, Any, ["4", "0.4", "5", "20"]),
        (Priority, Over(272_000), ["8", "0.8", "10", "30"]),
    ]),
    (&["gpt-6-luna"], &[
        (Standard, Any, ["0.1", "0.01", "0.125", "0.5"]),
        (Standard, Over(272_000), ["0.2", "0.02", "0.25", "0.75"]),
        (Priority, Any, ["0.2", "0.02", "0.25", "1"]),
        (Priority, Over(272_000), ["0.4", "0.04", "0.5", "1.5"]),
    ]),
    // Copilot serves OpenAI's Decisions endpoint under `gpt-6-luna-decisions`
    // while GitHub's billing page lists only chat `gpt-6-luna`. OpenAI bills
    // Decisions at GPT-6 Luna's standard input and prompt-caching rates across
    // both context bands (30m cache writes only; Decisions has no service_tier
    // lane) and does not charge for output tokens.
    // https://developers.openai.com/api/docs/guides/decisions#pricing-and-availability
    // https://developers.openai.com/api/docs/pricing
    // https://developers.openai.com/api/reference/resources/decisions/methods/create
    (&["gpt-6-luna-decisions"], &[
        (Standard, Any, ["0.1", "0.01", "0.125", ""]),
        (Standard, Over(272_000), ["0.2", "0.02", "0.25", ""]),
    ]),
    // GPT-5.6 Sol, and the lane Copilot publishes as the separate raw variant
    // `gpt-5.6-sol-fast` and this table reaches through the merged public id.
    // Rates are OpenAI's published ones for the tier each lane is served at, in
    // keeping with the rest of this table: it records what the same request
    // would have cost at the vendor, not what GitHub charges for it — `gpt-4.1`
    // is quoted here at OpenAI's $2/$0.50/$8 while Copilot serves it for zero.
    //
    // Which lane is which comes from Copilot's own catalog, which quotes models
    // in credits per million tokens (microsoft/vscode names the unit in
    // `agentModelPricing.ts`). Sol is quoted at 200/20/250/1000 and the `-fast`
    // variant at exactly double, and the variant's response reports
    // `service_tier: "priority"` — so the suffixed id is Sol's accelerated
    // lane, which OpenAI sells as Fast mode, and not a second model.
    // https://platform.openai.com/docs/pricing
    // https://github.com/sst/models.dev/blob/0b2318a699fb140b7e568228e05d3212c9f095dc/providers/openai/models/gpt-5.6-sol.toml
    (&["gpt-5.6-sol"], &[
        (Standard, Any, ["4", "0.4", "5", "20"]),
        (Standard, Over(272_000), ["8", "0.8", "10", "30"]),
        (Priority, Any, ["8", "0.8", "10", "40"]),
        (Priority, Over(272_000), ["16", "1.6", "20", "60"]),
    ]),
    // Terra and Luna at OpenAI's current standard rates; the values they
    // replace were the launch card OpenAI has since cut, Luna's by a factor of
    // five. Neither publishes a `-fast` sibling in Copilot's catalog, so
    // neither has an accelerated lane to price. Luna is also the one place
    // where Copilot and OpenAI disagree on the long-context boundary rather
    // than the rate — Copilot caps Luna's default band at 200k where OpenAI's
    // card steps every GPT-5.6 model at 272k — and the threshold here follows
    // the rate card it prices against.
    // https://platform.openai.com/docs/pricing
    // https://github.com/sst/models.dev/blob/9b6e58f1e296f12af4d06a04bb216dcf73baba5a/providers/openai/models/gpt-5.6-terra.toml
    (&["gpt-5.6-terra"], &[
        (Standard, Any, ["2", "0.2", "2.5", "12"]),
        (Standard, Over(272_000), ["4", "0.4", "5", "18"]),
    ]),
    (&["gpt-5.6-luna"], &[
        (Standard, Any, ["0.2", "0.02", "0.25", "1.2"]),
        (Standard, Over(272_000), ["0.4", "0.04", "0.5", "1.8"]),
    ]),
    // Copilot's live catalog exposes a 1.05M context window for GPT-5.5/5.4;
    // OpenAI reprices the whole request above 272k input tokens.
    // https://web.archive.org/web/20260709205359/https://platform.openai.com/docs/pricing
    (&["gpt-5.5"], &[
        (Standard, Any, ["5", "0.5", "", "30"]),
        (Standard, Over(272_000), ["10", "1", "", "45"]),
    ]),
    (&["gpt-5.4"], &[
        (Standard, Any, ["2.5", "0.25", "", "15"]),
        (Standard, Over(272_000), ["5", "0.5", "", "22.5"]),
    ]),
    (&["gpt-5.4-mini"], &[(Standard, Any, ["0.75", "0.075", "", "4.5"])]),
    (&["gpt-5.4-nano"], &[(Standard, Any, ["0.2", "0.02", "", "1.25"])]),
    (&["gpt-5.2", "gpt-5.2-codex", "gpt-5.3", "gpt-5.3-codex"], &[(Standard, Any, ["1.75", "0.175", "", "14"])]),
    (&["gpt-5.1-codex-mini"], &[(Standard, Any, ["0.25", "0.025", "", "2"])]),
    (&["gpt-5.1*"], &[(Standard, Any, ["1.25", "0.125", "", "10"])]),
    (&["gpt-5-mini"], &[(Standard, Any, ["0.25", "0.025", "", "2"])]),
    (&["gpt-4.1*"], &[(Standard, Any, ["2", "0.5", "", "8"])]),
    (&["gpt-41-copilot"], &[(Standard, Any, ["2", "0.5", "", "8"])]),
    (&["gpt-4o", "gpt-4o-####-##-##"], &[(Standard, Any, ["2.5", "1.25", "", "10"])]),
    (&["gpt-4-o-preview"], &[(Standard, Any, ["2.5", "1.25", "", "10"])]),
    (&["gpt-4o-mini*"], &[(Standard, Any, ["0.15", "0.075", "", "0.6"])]),
    (&["gpt-4", "gpt-4-0613"], &[(Standard, Any, ["30", "", "", "60"])]),
    (&["gpt-4-0125-preview"], &[(Standard, Any, ["10", "", "", "30"])]),
    (&["gpt-3.5-turbo"], &[(Standard, Any, ["0.5", "", "", "1.5"])]),
    (&["gpt-3.5-turbo-0613"], &[(Standard, Any, ["1.5", "", "", "2"])]),
    // Google charges higher whole-request rates above 200k input tokens.
    // https://ai.google.dev/gemini-api/docs/pricing
    // https://github.com/sst/models.dev/blob/6dfc39c81b6cd57a91c155aa7b4f68ed1b360da0/providers/google/models/gemini-3.1-pro-preview.toml
    (&["gemini-2.5-pro"], &[(Standard, Any, ["1.25", "0.125", "", "10"])]),
    (&["gemini-3-flash-preview"], &[(Standard, Any, ["0.5", "0.05", "", "3"])]),
    (&["gemini-3.1-pro-preview"], &[
        (Standard, Any, ["2", "0.2", "", "12"]),
        (Standard, Over(200_000), ["4", "0.4", "", "18"]),
    ]),
    (&["gemini-3.5-flash"], &[(Standard, Any, ["1.5", "0.15", "", "9"])]),
    // Gemini 3.6, 3.7 and 3.8 Flash share one promotional rate card, halved
    // from the standard $1.50/$0.15/$7.50 through 2026-12-31 and reverting on
    // 2027-01-01 — recheck the trio after that date. All three are among the
    // Gemini 3 models Google excludes from the >200k tier: the Vertex table
    // lists identical rates in both columns, and Copilot's catalog quotes one
    // band whose `long_context` repeats the default. Gemini 3.8 Flash reached
    // GA on 2026-09-02 with this stable id; two Copilot accounts returned the
    // same 1,048,576-token capability and rate metadata.
    // https://ai.google.dev/gemini-api/docs/models/gemini-3.8-flash
    // https://ai.google.dev/gemini-api/docs/pricing#gemini-3.8-flash
    // https://github.com/github/docs/blob/f067ad0f9840f1b4afb5a801a77f74ef70951189/data/tables/copilot/model-release-status.yml
    // https://cloud.google.com/vertex-ai/generative-ai/pricing
    (&["gemini-3.6-flash", "gemini-3.7-flash", "gemini-3.8-flash"], &[(Standard, Any, ["0.75", "0.075", "", "3.75"])]),
    // Gemini 4 Argon and Carbon both moved off their half-price launch promo
    // ($2/$0.10/$10) to Google's standard $4/$0.20/$20 rates on 2026-12-01.
    // Argon was deprecated on 2026-12-01, retired on Copilot on 2026-12-14, and
    // routes to Carbon at Carbon rates effective 2026-12-15. All Gemini 4 models
    // (including Gemini Helium, published under the bare `gemini-helium` id on
    // 2026-12-18) share a single flat 1M-token Default band with implicit
    // caching only; Google's 1.25× cache-write charge for Gemini 4 takes effect
    // on 2027-01-12 — recheck these entries after that date. Google sells
    // Batch/Flex/Priority lanes too, but with no published `serviceTier`
    // coordinate for Copilot these entries stay Base-only.
    // https://github.blog/changelog/2026-12-18-gemini-helium-in-github-copilot/
    // https://docs.github.com/en/copilot/reference/copilot-billing/models-and-pricing
    // https://ai.google.dev/gemini-api/docs/pricing#gemini-4-carbon
    // https://ai.google.dev/gemini-api/docs/pricing#gemini-helium
    // https://ai.google.dev/gemini-api/docs/deprecations#gemini-4-models
    // https://ai.google.dev/gemini-api/docs/caching#gemini-4-caching-pricing-changes
    // https://github.com/anomalyco/models.dev/blob/a804b351d0f001138b9031faea6aee7581ef5a59/providers/google/models/gemini-4-argon.toml
    // https://github.com/anomalyco/models.dev/blob/0be56b53872bb867f48ed6d7347695adac68c254/providers/github-copilot/models/gemini-4-carbon.toml
    // https://github.com/anomalyco/models.dev/blob/a6e15179a9bfdc5fd6d77e0d8698f580de437c57/providers/github-copilot/models/gemini-helium.toml
    (&["gemini-4-argon", "gemini-4-carbon"], &[(Standard, Any, ["4", "0.2", "", "20"])]),
    (&["gemini-4-hydrogen", "gemini-helium"], &[(Standard, Any, ["1.5", "0.075", "", "7.5"])]),
    (&["gemini-4-neon"], &[(Standard, Any, ["3", "0.15", "", "15"])]),
    // xAI reprices the whole request at 2× once the prompt reaches 200k tokens.
    // Cached-read is xAI's own published $0.30/$0.60; Copilot's catalog and
    // LiteLLM both carry $0.50/$1.00 for that metric, which the vendor contradicts.
    // https://web.archive.org/web/20260801110442/https://docs.x.ai/developers/pricing
    (&["grok-4.5"], &[
        (Standard, Any, ["2", "0.3", "", "6"]),
        (Standard, From(200_000), ["4", "0.6", "", "12"]),
    ]),
    // Grok 4.6 keeps 4.5's input and output rates and charges more for cached
    // reads. Here xAI, Copilot's catalog and models.dev all publish the same
    // $0.50/$1.00, so this entry carries no counterpart to the cached-read
    // conflict recorded on 4.5 above.
    (&["grok-4.6"], &[
        (Standard, Any, ["2", "0.5", "", "6"]),
        (Standard, From(200_000), ["4", "1", "", "12"]),
    ]),
    // Grok 4.7 retains 4.6's two whole-request context bands. Copilot's live
    // catalog exposes the same 500k limit and `/responses` endpoint, and a
    // direct request through the first production account completed successfully.
    // https://docs.x.ai/developers/models/grok-4-7
    // https://docs.x.ai/developers/pricing
    // https://github.com/anomalyco/models.dev/blob/3d6dcd13b178feed787d98a6c3e5efb9cc4f4c9d/providers/xai/models/grok-4.7.toml
    (&["grok-4.7"], &[
        (Standard, Any, ["2", "0.5", "", "6"]),
        (Standard, From(200_000), ["4", "1", "", "12"]),
    ]),
    (&["grok-code-fast*"], &[(Standard, Any, ["0.2", "", "", "1.5"])]),
    (&["goldeneye"], &[(Standard, Any, ["1.25", "0.125", "", "10"])]),
    (&["raptor-mini"], &[(Standard, Any, ["0.25", "0.025", "", "2"])]),
    (&["minimax-m2.5"], &[(Standard, Any, ["0.3", "", "", "1.2"])]),
    // Microsoft sells no MAI-Code API, so Copilot's own catalog quote is the
    // only rate surface either of these has; the 1-Flash entry below already
    // reflects it. Unlike its predecessor, 1.1-Flash quotes a cache-write rate.
    // https://github.com/microsoft/vscode/blob/5582533430f001c356c9eb45d2de5faae08e7481/src/vs/platform/agentHost/common/agentModelPricing.ts
    (&["mai-code-1.1-flash"], &[(Standard, Any, ["0.2", "0.02", "0.25", "1.2"])]),
    (&["mai-code-1-flash*"], &[(Standard, Any, ["0.75", "0.075", "", "4.5"])]),
    // MAI Code 2 and MAI Code 2 Flash reached GA on 2026-11-17 at half-price
    // launch promotional rates through 2027-05-17, doubling on 2027-05-17
    // ($1.00/$0.05/$5.00 and $0.10/$0.01/$0.50 respectively) — recheck both
    // after that date. Neither quotes a cache-write rate or a long-context band.
    // https://docs.github.com/en/copilot/reference/copilot-billing/models-and-pricing
    // https://microsoft.ai/news/introducing-mai-code-2-and-mai-code-2-flash/
    // https://github.com/anomalyco/models.dev/blob/cd2f97fc0f772de252385285a3118a8ff170df12/providers/github-copilot/models/mai-code-2.toml
    // https://github.com/anomalyco/models.dev/blob/d6f89810f3c6e55bc21b7aeb72fbe5819df598b2/providers/github-copilot/models/mai-code-2-flash.toml
    (&["mai-code-2"], &[(Standard, Any, ["0.5", "0.025", "", "2.5"])]),
    (&["mai-code-2-flash"], &[(Standard, Any, ["0.05", "0.005", "", "0.25"])]),
    // Of this server only, down to `hawk-*`. GitHub hosts K3.1 Pro at Moonshot
    // AI's rates; the catalog also quotes the write that the page leaves out.
    // https://docs.github.com/en/copilot/reference/copilot-billing/models-and-pricing
    // https://platform.kimi.ai/docs/pricing/chat
    (&["kimi-k3.1-pro"], &[(Standard, Any, ["2", "0.2", "2", "10"])]),
    // "Kimi K3 (GitHub)", under two ids. The page does not list it; these are
    // the catalog's `billing.token_prices`, in credits of $0.01, as of
    // 2026-12-31, and Moonshot AI's own but for writes, which it does not quote.
    (&["kimi-k3-base", "kimi-k3-copilot"], &[(Standard, Any, ["3", "0.3", "", "15"])]),
    // Previews, for which the catalog's quote as of 2026-12-31 is the only one.
    // `mai-code-2.1` and `eagle-bald` are at half of the quoted $1/$0.05/$5
    // through 2027-05-17, as MAI Code 2 is: recheck after that date.
    (&["mai-code-2.1", "eagle-bald"], &[(Standard, Any, ["0.5", "0.025", "", "2.5"])]),
    (&["albatross", "hawk-goshawk", "hawk-redtail"], &[(Standard, Any, ["0.1", "0.01", "", "0.5"])]),
    // Copilot's catalog reports zero token prices for Microsoft-Decision-1 and
    // Microsoft-Decision-1.1 (`microsoft-decision-1-1`) and GitHub's billing page
    // does not list either. Microsoft sells both in Foundry at a single Global
    // Standard input rate of $0.042 / 1M tokens (`Microsoft Decision 1 1M Tokens`
    // and `Decision 1.1 Gl 1M Tokens`) with output tokens included at no charge
    // and no separate cache meter.
    // https://prices.azure.com/api/retail/prices?$filter=productName%20eq%20%27Microsoft%20Decision%20Models%27
    // https://techcommunity.microsoft.com/blog/azure-ai-foundry-blog/introducing-microsoft-decision-1-1-build-faster-more-efficient-ai-applications-w/4573877
    (&["microsoft-decision-1"], &[(Standard, Any, ["0.042", "", "", ""])]),
    (&["microsoft-decision-1-1"], &[(Standard, Any, ["0.042", "", "", ""])]),
    (&["text-embedding-3-small*"], &[(Standard, Any, ["0.02", "", "", "0"])]),
    (&["text-embedding-ada-002"], &[(Standard, Any, ["0.1", "", "", "0"])]),
    // No rule for `trajectory-compaction`, and none is coming: Copilot quotes
    // its internal compaction helper at zero, but this table records vendor
    // rates rather than Copilot's charges — the same reason `gpt-4.1` above
    // carries OpenAI's price and not the zero Copilot bills for it — and no
    // vendor sells that model.
];

/// GPT Image 2.5 Flare is a preview-gated image model. OpenAI bills its text
/// and image input separately and prices output only in image tokens; the
/// cached image rate has no `BILLING_METRICS` member, so the entry records
/// the text cache rate alone, exactly as the Codex image model does.
/// https://developers.openai.com/api/docs/pricing#image-generation
const GPT_IMAGE_2_5_FLARE: [(BillingMetric, &str); 4] = [
    (Input, "5"),
    (CacheRead, "1.25"),
    (BillingMetric::InputImageTokens, "8"),
    (BillingMetric::OutputImageTokens, "30"),
];

fn is_match(pattern: &str, id: &str) -> bool {
    if let Some(start) = pattern.strip_suffix('*') {
        return id.starts_with(start);
    }
    let is_same = |(pattern, own): (u8, u8)| pattern == own || pattern == b'#' && own.is_ascii_digit();
    pattern.len() == id.len() && pattern.bytes().zip(id.bytes()).all(is_same)
}

/// `pricingForCopilotPublicModelId`.
pub fn pricing_for_public_model(id: &str) -> Option<ModelPricing> {
    if id == "gpt-image-2.5-flare" {
        let entry = token_pricing_entry(&GPT_IMAGE_2_5_FLARE, None).expect("published rates are well formed");
        return Some(ModelPricing { entries: vec![entry] });
    }
    let (_, lanes) = PRICING
        .iter()
        .find(|(names, _)| names.iter().any(|name| is_match(name, id)))?;
    let entry = |(tier, band, rates): &(Tier, Band, Rates)| {
        let rates = [Input, CacheRead, CacheWrite, Output].into_iter().zip(*rates);
        let rates: Vec<_> = rates.filter(|(_, rate)| !rate.is_empty()).collect();
        let mut selector = Map::new();
        let tier = match tier {
            Standard => None,
            Fast => Some("fast"),
            Priority => Some("priority"),
        };
        if let Some(tier) = tier {
            selector.insert("serviceTier".to_owned(), tier.into());
        }
        let tokens = match band {
            Any => None,
            Over(tokens) => Some(json!({ "operator": "gt", "value": tokens })),
            From(tokens) => Some(json!({ "operator": "gte", "value": tokens })),
        };
        if let Some(tokens) = tokens {
            selector.insert("inputTokens".to_owned(), tokens);
        }
        let selector = (!selector.is_empty()).then_some(Value::Object(selector));
        token_pricing_entry(&rates, selector).expect("published rates are well formed")
    };
    let entries = lanes.iter().map(entry).collect();
    Some(ModelPricing { entries })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_models_by_pattern() {
        for id in [
            "gpt-4o",
            "gpt-4o-2024-11-20",
            "gpt-4o-mini-x",
            "gpt-5.1-codex",
            "claude-opus-4-7",
            "kimi-k3-copilot",
            "hawk-redtail",
        ] {
            assert!(pricing_for_public_model(id).is_some(), "{id}");
        }
        for id in [
            "gpt-4o-2024-11",
            "gpt-5.5-x",
            "claude-opus-4-9",
            "trajectory-compaction",
            // Quoted at zero, and nobody sells them.
            "copilot-search-a",
        ] {
            assert!(pricing_for_public_model(id).is_none(), "{id}");
        }
        for (names, _) in PRICING {
            let id = names[0].replace('*', "");
            assert!(pricing_for_public_model(&id).is_some(), "{id}");
        }
    }
}
