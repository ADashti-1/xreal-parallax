# Security Policy

## Protecting Secrets & Personal Data

This repository enforces a zero-secrets policy:
- **Never commit** `.env` files, API keys, OAuth tokens, private keys, databases (`.db`/`.sqlite`), or personal documents (`.xlsx`/`.docx`).
- Store credentials in environment variables (see `.env.example` where provided) or your OS keychain.

## Local Pre-Commit Secret Scanner

A zero-dependency Git hook is included at `.githooks/pre-commit`. Enable it once after cloning:

```bash
git config core.hooksPath .githooks
```

It automatically blocks commits containing API keys/tokens, private keys, forbidden sensitive files, or hardcoded personal paths.

## Reporting a Vulnerability

If you discover a security issue or accidentally exposed credential, please open a private security advisory on GitHub or contact the repository owner directly before disclosing publicly.