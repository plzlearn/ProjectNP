-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Undying (T060): the depleted gather nodes of each layer (copy of the open world). Every layer
-- has its own copy of every node, so a node's row names its layer. The rows already stored are
-- layer 1's, the only layer before this migration: they keep every value and get layer 1. No
-- row is removed. A sim of an older build saves with ON CONFLICT (level, gde_ref), which has no
-- unique index after this migration, so this ships with the sims that save by layer.

ALTER TABLE world_gather_node
    ADD COLUMN layer SMALLINT NOT NULL DEFAULT 1 CHECK (layer >= 1);

ALTER TABLE world_gather_node DROP CONSTRAINT world_gather_node_pkey;

ALTER TABLE world_gather_node ADD PRIMARY KEY (level, layer, gde_ref);
