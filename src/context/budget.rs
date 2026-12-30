//! Preliminary context budgeting and replaceable approximate token estimation.
//!
//! All token counts computed in this module are explicit heuristic **estimates**
//! (never exact provider tokenizer measurements). Actual provider-reported usage
//! is kept in separate `Option<u64>` fields populated only after inference.

/// Default conservative heuristic ratio used by [`ApproxCharsPerTokenEstimator`].
///
/// Using `3` characters/token aligns context compilation, prompt-envelope
/// estimation, dry-run planning, and `num_ctx` sizing on one consistent contract
/// so code/diff-heavy prompts do not silently exceed their token budgets.
///
/// NOTE: This ratio is an approximation only (never an exact tokenizer count).
pub const DEFAULT_CHARS_PER_TOKEN: u64 = 3;

/// Replaceable approximate token estimator interface.
///
/// Implementations must declare an explicit [`Self::method_name`] so compiled
/// packages never present heuristic estimates as exact tokenizer counts.
pub trait TokenEstimator {
    /// Human-readable identifier of the estimation method.
    fn method_name(&self) -> String;

    /// Estimate token count for a UTF-8 text slice.
    fn estimate_text(&self, text: &str) -> u64;

    /// Estimate token count for raw bytes (uses lossy UTF-8 conversion by default).
    fn estimate_bytes(&self, bytes: &[u8]) -> u64 {
        let lossy = String::from_utf8_lossy(bytes);
        self.estimate_text(&lossy)
    }
}

/// Default character-based heuristic estimator (`ceil(chars / chars_per_token)`).
///
/// This is an approximation only, not an exact model tokenizer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApproxCharsPerTokenEstimator {
    pub chars_per_token: u64,
}

impl ApproxCharsPerTokenEstimator {
    /// Construct an estimator, clamping `chars_per_token` to at least `1`.
    pub fn new(chars_per_token: u64) -> Self {
        Self {
            chars_per_token: chars_per_token.max(1),
        }
    }
}

impl Default for ApproxCharsPerTokenEstimator {
    fn default() -> Self {
        Self::new(DEFAULT_CHARS_PER_TOKEN)
    }
}

impl TokenEstimator for ApproxCharsPerTokenEstimator {
    fn method_name(&self) -> String {
        format!("approx_chars_ceil_div_{}", self.chars_per_token.max(1))
    }

    fn estimate_text(&self, text: &str) -> u64 {
        if text.is_empty() {
            return 0;
        }
        let chars = text.chars().count() as u64;
        let divisor = self.chars_per_token.max(1);
        chars.div_ceil(divisor)
    }
}

/// Preliminary compilation limits supplied before model capability evaluation.
///
/// This struct intentionally does not encode model-specific context windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreliminaryBudget {
    /// Preliminary ceiling on estimated input tokens before reservations.
    pub max_estimated_input_tokens: u64,
    /// Hard maximum size of the serialized rendered context in UTF-8 bytes.
    pub max_serialized_bytes: usize,
    /// Output tokens reserved out of `max_estimated_input_tokens` (subtracted once).
    pub reserved_output_tokens: u64,
    /// Safety margin tokens reserved out of `max_estimated_input_tokens` (subtracted once).
    pub safety_margin_tokens: u64,
    /// Estimated prompt envelope overhead (system prompt, rules, evidence ID list, framing)
    /// reserved once BEFORE context evidence selection.
    pub prompt_envelope_tokens: u64,
    /// Optional cap on the number of staged files with detailed evidence included.
    pub max_selected_files: Option<usize>,
    /// Optional cap on total selected evidence units across hunks, symbols, imports, and links.
    pub max_evidence_units: Option<usize>,
}

impl PreliminaryBudget {
    /// Construct a preliminary budget with explicit token and byte ceilings.
    pub fn new(max_estimated_input_tokens: u64, max_serialized_bytes: usize) -> Self {
        Self {
            max_estimated_input_tokens,
            max_serialized_bytes,
            reserved_output_tokens: 0,
            safety_margin_tokens: 0,
            prompt_envelope_tokens: 0,
            max_selected_files: None,
            max_evidence_units: None,
        }
    }

    /// Set output-token and safety-margin reservations.
    pub fn with_reservations(
        mut self,
        reserved_output_tokens: u64,
        safety_margin_tokens: u64,
    ) -> Self {
        self.reserved_output_tokens = reserved_output_tokens;
        self.safety_margin_tokens = safety_margin_tokens;
        self
    }

    /// Reserve estimated prompt envelope overhead (system, rules, evidence IDs, framing).
    pub fn with_prompt_envelope(mut self, prompt_envelope_tokens: u64) -> Self {
        self.prompt_envelope_tokens = prompt_envelope_tokens;
        self
    }

    /// Set optional maximum number of selected files and evidence units.
    pub fn with_limits(
        mut self,
        max_selected_files: Option<usize>,
        max_evidence_units: Option<usize>,
    ) -> Self {
        self.max_selected_files = max_selected_files;
        self.max_evidence_units = max_evidence_units;
        self
    }

    /// Signed remaining input-token budget after subtracting reservations and prompt envelope once.
    ///
    /// Negative values indicate that reservations already exceed the ceiling.
    pub fn raw_available_input_tokens(&self) -> i128 {
        i128::from(self.max_estimated_input_tokens)
            - i128::from(self.reserved_output_tokens)
            - i128::from(self.safety_margin_tokens)
            - i128::from(self.prompt_envelope_tokens)
    }

    /// Effective non-negative input-token budget (never manufactures capacity).
    pub fn available_input_tokens(&self) -> u64 {
        let raw = self.raw_available_input_tokens();
        if raw <= 0 {
            0
        } else {
            raw.min(i128::from(u64::MAX)) as u64
        }
    }
}

/// Separation of preliminary limits, estimated cost, and future actual usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextCost {
    /// Approximate input-token estimate for the rendered context (NOT exact).
    pub estimated_input_tokens: u64,
    /// Exact UTF-8 byte length of the rendered context.
    pub estimated_serialized_bytes: usize,
    /// Declared method used to compute `estimated_input_tokens`.
    pub estimation_method: String,
    /// Effective net input-token ceiling after reservations.
    pub effective_input_token_budget: u64,
    /// Hard serialized byte ceiling.
    pub effective_byte_budget: usize,
    /// Output tokens reserved in the preliminary budget.
    pub reserved_output_tokens: u64,
    /// Safety margin tokens reserved in the preliminary budget.
    pub safety_margin_tokens: u64,
    /// Whether `estimated_input_tokens <= effective_input_token_budget`.
    pub is_within_token_budget: bool,
    /// Whether `estimated_serialized_bytes <= effective_byte_budget`.
    pub is_within_byte_budget: bool,
    /// Actual provider-reported input token count (unavailable during compilation).
    pub actual_provider_input_tokens: Option<u64>,
    /// Actual provider-reported output token count (unavailable during compilation).
    pub actual_provider_output_tokens: Option<u64>,
}
