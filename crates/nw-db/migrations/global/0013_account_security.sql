-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Undying account security (2026-12-06).
-- Emails and IP addresses are stored only encrypted (XChaCha20-Poly1305, *_enc) and as a keyed
-- HMAC-SHA256 of the normalised value (*_hash) for lookups. The key is not in the database.
-- Old accounts keep email NULL; email_verified stays false until a mail service exists.

ALTER TABLE account ADD COLUMN email_enc BYTEA NULL;
ALTER TABLE account ADD COLUMN email_hash BYTEA NULL;
ALTER TABLE account ADD COLUMN email_verified BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE account ADD COLUMN last_login_at TIMESTAMPTZ NULL;
ALTER TABLE account ADD COLUMN ban_reason TEXT NULL;
ALTER TABLE account ADD CONSTRAINT account_email_hash_key UNIQUE (email_hash);
ALTER TABLE account ADD CONSTRAINT account_email_pair
    CHECK ((email_enc IS NULL) = (email_hash IS NULL));

-- One row per account and address: sign-up and every login.
CREATE TABLE account_ip (
    account_id UUID NOT NULL REFERENCES account (account_id) ON DELETE CASCADE,
    ip_hash BYTEA NOT NULL,
    ip_enc BYTEA NOT NULL,
    first_seen TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen TIMESTAMPTZ NOT NULL DEFAULT now(),
    seen_count BIGINT NOT NULL DEFAULT 1 CHECK (seen_count > 0),
    PRIMARY KEY (account_id, ip_hash)
);

CREATE INDEX account_ip_hash_idx ON account_ip (ip_hash);

-- Bans of an address or an email (account bans stay on account). A ban is on while lifted_at
-- is NULL and expires_at is NULL or later than now.
CREATE TABLE value_ban (
    id BIGSERIAL PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('ip', 'email')),
    value_hash BYTEA NOT NULL,
    value_enc BYTEA NOT NULL,
    reason TEXT NOT NULL CHECK (reason <> ''),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NULL,
    created_by TEXT NOT NULL,
    lifted_at TIMESTAMPTZ NULL
);

CREATE INDEX value_ban_lookup_idx ON value_ban (kind, value_hash) WHERE lifted_at IS NULL;

-- Room for a later second factor (not used yet): the TOTP secret sealed like the email, the
-- chosen factor, and hashed one-time recovery codes.
ALTER TABLE account ADD COLUMN totp_secret_enc BYTEA NULL;
ALTER TABLE account ADD COLUMN second_factor TEXT NOT NULL DEFAULT 'none'
    CHECK (second_factor IN ('none', 'email', 'totp'));

CREATE TABLE account_recovery_code (
    account_id UUID NOT NULL REFERENCES account (account_id) ON DELETE CASCADE,
    code_hash BYTEA NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    used_at TIMESTAMPTZ NULL,
    PRIMARY KEY (account_id, code_hash)
);
