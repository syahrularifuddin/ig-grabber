# AI PR review

This repository calls the shared reviewer in
[syahrularifuddin/workflows](https://github.com/syahrularifuddin/workflows)
(`ai-review.yml@main`). The review script, its tests and its security notes live there.

- Trigger: `CI` (`.github/workflows/ci.yml`) completing on a PR, or a manual run of **AI PR Review** with a PR number and full head SHA.
- Secrets: `REVIEW_APP_ID`, `REVIEW_APP_PRIVATE_KEY`, `LLM_API_KEY`.
- Optional variables: `LLM_BASE_URL`, `LLM_MODEL`, `LLM_MAX_TOKENS`, `LLM_TEMPERATURE`.
- Branch protection requires the `AI Review` commit status and the CI checks separately.
