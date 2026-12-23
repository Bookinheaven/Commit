//! Evidence-grounded commit-message generation, structured parsing, and validation.

pub mod model;
pub mod parser;
pub mod prompt;
pub mod service;
pub mod validator;

pub use model::{
    CandidateValidation, CommitConvention, CommitConventionRules, CommitMessage, CommitMessageBody,
    CommitMessageCandidate, CommitMessageFooter, EvidenceReference, GenerationDiagnostics,
    GenerationFailure, GenerationOptions, GenerationRequest, GenerationResult, MessageStyle,
    ValidationIssue, ValidationSeverity, ValidationStatus, ValidationWarning,
};
pub use parser::{ParsedCandidatePayload, ResponseParseError, parse_candidate_response};
pub use prompt::{
    BuiltPrompt, EvidenceCatalog, PrimaryGeneratorRequestFactory, build_generation_prompt,
    estimate_prompt_envelope_tokens, sanitize_untrusted_delimiters,
};
pub use service::{MAX_CANDIDATE_COUNT, generate_candidates, resume_candidate_generation};
pub use validator::{validate_candidate, validate_candidate_with_style};
