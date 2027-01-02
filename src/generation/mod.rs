//! Evidence-grounded commit-message generation, structured parsing, and validation.

pub mod model;
pub mod parser;
pub mod prompt;
pub mod scope;
pub mod service;
pub mod validator;

pub use model::{
    CandidateProvenance, CandidateReviewState, CandidateValidation, CommitConvention,
    CommitConventionRules, CommitMessage, CommitMessageBody, CommitMessageCandidate,
    CommitMessageFooter, ContextCoverageSummary, EvidenceReference, GenerationDiagnostics,
    GenerationFailure, GenerationOptions, GenerationRequest, GenerationResult, MessageStyle,
    ProfileAlternative, ProfileCompatibilityEntry, ProfileRecoveryInfo, RevisionContext,
    ValidationIssue, ValidationSeverity, ValidationStatus, ValidationWarning,
    candidate_quality_rank, check_candidate_acceptance,
};
pub use parser::{
    ParsedCandidatePayload, ResponseParseError, dedupe_repeated_conventional_prefix,
    parse_candidate_response, strip_duplicate_type_prefix,
};
pub use prompt::{
    BuiltPrompt, EvidenceCatalog, PrimaryGeneratorRequestFactory, build_generation_prompt,
    estimate_prompt_envelope_tokens, sanitize_untrusted_delimiters,
};
pub use scope::{
    ResolvedScope, apply_deterministic_scope, resolve_deterministic_scope,
    resolve_scope_with_feedback,
};
pub use service::{MAX_CANDIDATE_COUNT, generate_candidates, resume_candidate_generation};
pub use validator::{validate_candidate, validate_candidate_with_style};
