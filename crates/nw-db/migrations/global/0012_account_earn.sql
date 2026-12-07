-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Undying earn store (2026-12-06): what each account earned by playing.
-- account_earn: the active play time not yet paid (less than one payout period), so a partial
-- hour survives a logout, a relog and a move to another sim. A sim adds what it counted and the
-- database pays each full period in the same transaction.
-- account_earn_milestone: the level milestones an account was paid for (once per account).
-- account_earn_event: the events an account was paid for (an expedition run, a match, a war),
-- by a key the sim makes from the instance, so a repeat never pays twice.

CREATE TABLE account_earn (
    account_id UUID PRIMARY KEY REFERENCES account (account_id) ON DELETE CASCADE,
    active_ms BIGINT NOT NULL DEFAULT 0 CHECK (active_ms >= 0),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE account_earn_milestone (
    account_id UUID NOT NULL REFERENCES account (account_id) ON DELETE CASCADE,
    level INTEGER NOT NULL CHECK (level > 0),
    paid_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, level)
);

CREATE TABLE account_earn_event (
    account_id UUID NOT NULL REFERENCES account (account_id) ON DELETE CASCADE,
    event_key TEXT NOT NULL CHECK (event_key <> ''),
    paid_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, event_key)
);
