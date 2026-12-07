-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Undying authenticator second step (2026-12-06). The TOTP secret is account.totp_secret_enc
-- (0013, sealed with the PII key); second_factor becomes 'totp' once one code confirmed it.
-- totp_last_step: the newest 30-second step accepted, so a code works once.
-- totp_failures / totp_locked_until: wrong codes in a row and the lockout they caused.
-- pending_login: the short-lived token between the password and the code (SHA-256 only).
-- launcher_session.second_factor_done: sessions made after the second step.
-- account_security_event: lockouts and owner resets, with the sealed address.

ALTER TABLE account ADD COLUMN totp_last_step BIGINT NULL;
ALTER TABLE account ADD COLUMN totp_failures INTEGER NOT NULL DEFAULT 0 CHECK (totp_failures >= 0);
ALTER TABLE account ADD COLUMN totp_locked_until TIMESTAMPTZ NULL;

ALTER TABLE launcher_session ADD COLUMN second_factor_done BOOLEAN NOT NULL DEFAULT false;

CREATE TABLE pending_login (
    token_hash BYTEA PRIMARY KEY,
    account_id UUID NOT NULL REFERENCES account (account_id) ON DELETE CASCADE,
    ip_hash BYTEA NOT NULL,
    purpose TEXT NOT NULL CHECK (purpose IN ('enrol', 'login')),
    expires_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX pending_login_account_idx ON pending_login (account_id);
CREATE INDEX pending_login_expires_idx ON pending_login (expires_at);

CREATE TABLE account_security_event (
    id BIGSERIAL PRIMARY KEY,
    account_id UUID NOT NULL REFERENCES account (account_id) ON DELETE CASCADE,
    at TIMESTAMPTZ NOT NULL DEFAULT now(),
    event TEXT NOT NULL CHECK (event <> ''),
    ip_hash BYTEA NULL,
    ip_enc BYTEA NULL
);

CREATE INDEX account_security_event_account_idx ON account_security_event (account_id, id);
