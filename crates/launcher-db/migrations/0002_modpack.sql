-- modpack ecosystem: local packs, published releases, per-instance installs, the
-- three-way sync state and the remotes a pack is published to.
--
-- this migration is separate from 0001 so an existing launcher database can be upgraded
-- forward without rebuilding; it only adds tables.

CREATE TABLE packs (
    id          TEXT PRIMARY KEY NOT NULL,
    name        TEXT NOT NULL,
    slug        TEXT UNIQUE,
    description TEXT,
    source_type TEXT NOT NULL,
    source_url  TEXT,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_packs_source ON packs (source_type);

CREATE TABLE pack_releases (
    id            TEXT PRIMARY KEY NOT NULL,
    pack_id       TEXT NOT NULL REFERENCES packs (id) ON DELETE CASCADE,
    version       TEXT NOT NULL,
    channel       TEXT NOT NULL,
    commit_ref    TEXT,
    lock_digest   TEXT,
    manifest_json TEXT,
    published_at  INTEGER,
    created_at    INTEGER NOT NULL,
    UNIQUE (pack_id, version)
) STRICT;

CREATE INDEX idx_pack_releases_channel ON pack_releases (pack_id, channel, published_at);

-- one pack per instance: the subscription head. base_release_id is the three-way "base".
CREATE TABLE pack_installs (
    id              TEXT PRIMARY KEY NOT NULL,
    instance_id     TEXT NOT NULL UNIQUE REFERENCES instances (id) ON DELETE CASCADE,
    pack_id         TEXT NOT NULL REFERENCES packs (id) ON DELETE CASCADE,
    release_id      TEXT REFERENCES pack_releases (id) ON DELETE SET NULL,
    base_release_id TEXT REFERENCES pack_releases (id) ON DELETE SET NULL,
    mode            TEXT NOT NULL,
    state           TEXT NOT NULL,
    lock_digest     TEXT,
    installed_at    INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_pack_installs_pack ON pack_installs (pack_id);
CREATE INDEX idx_pack_installs_state ON pack_installs (state);

CREATE TABLE pack_sync_states (
    id              TEXT PRIMARY KEY NOT NULL,
    pack_install_id TEXT NOT NULL REFERENCES pack_installs (id) ON DELETE CASCADE,
    file_path       TEXT NOT NULL,
    policy          TEXT NOT NULL,
    base_hash       TEXT,
    local_hash      TEXT,
    remote_hash     TEXT,
    state           TEXT NOT NULL,
    updated_at      INTEGER NOT NULL,
    UNIQUE (pack_install_id, file_path)
) STRICT;

CREATE INDEX idx_pack_sync_states_state ON pack_sync_states (pack_install_id, state);

CREATE TABLE pack_repositories (
    id              TEXT PRIMARY KEY NOT NULL,
    pack_id         TEXT NOT NULL REFERENCES packs (id) ON DELETE CASCADE,
    provider        TEXT NOT NULL,
    url             TEXT NOT NULL,
    default_branch  TEXT,
    credential_ref  TEXT,
    last_synced_at  INTEGER,
    created_at      INTEGER NOT NULL,
    UNIQUE (pack_id, provider, url)
) STRICT;

CREATE INDEX idx_pack_repositories_pack ON pack_repositories (pack_id);
