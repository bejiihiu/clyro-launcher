-- core launcher schema: instances, content-addressed storage, downloads, runtimes,
-- installation journal, metadata cache and maintenance jobs.
--
-- rules: TEXT ids, INTEGER unix seconds, JSON only as opaque TEXT payloads, no blobs.
-- all tables are STRICT so a typo in a binding fails instead of silently coercing.

CREATE TABLE instances (
    id              TEXT PRIMARY KEY NOT NULL,
    name            TEXT NOT NULL,
    game_version    TEXT NOT NULL,
    game_channel    TEXT NOT NULL,
    loader_id       TEXT,
    loader_version  TEXT,
    state           TEXT NOT NULL,
    generation      INTEGER NOT NULL DEFAULT 0 CHECK (generation >= 0),
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    last_played_at  INTEGER
) STRICT;

CREATE INDEX idx_instances_state ON instances (state);
CREATE INDEX idx_instances_game_version ON instances (game_version);

-- head of the per-instance installation journal: which generation is live and how far it got.
CREATE TABLE instance_installations (
    instance_id     TEXT PRIMARY KEY NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
    installation_id TEXT REFERENCES installations (id) ON DELETE SET NULL,
    generation      INTEGER NOT NULL DEFAULT 0 CHECK (generation >= 0),
    status          TEXT NOT NULL,
    updated_at      INTEGER NOT NULL,
    committed_at    INTEGER,
    error           TEXT
) STRICT;

CREATE INDEX idx_instance_installations_status ON instance_installations (status);

CREATE TABLE instance_settings (
    instance_id TEXT NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
    key         TEXT NOT NULL,
    value_json  TEXT NOT NULL,
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (instance_id, key)
) STRICT;

CREATE TABLE storage_roots (
    id         TEXT PRIMARY KEY NOT NULL,
    name       TEXT NOT NULL,
    path       TEXT NOT NULL UNIQUE,
    category   TEXT NOT NULL,
    priority   INTEGER NOT NULL DEFAULT 0,
    enabled    INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_storage_roots_category ON storage_roots (category, priority);

CREATE TABLE artifacts (
    id                  TEXT PRIMARY KEY NOT NULL,
    hash_algorithm      TEXT NOT NULL,
    hash                TEXT NOT NULL,
    size                INTEGER NOT NULL CHECK (size >= 0),
    storage_root_id     TEXT REFERENCES storage_roots (id) ON DELETE RESTRICT,
    storage_path        TEXT NOT NULL,
    verification_status TEXT NOT NULL,
    verified_at         INTEGER,
    created_at          INTEGER NOT NULL,
    last_accessed_at    INTEGER,
    UNIQUE (hash_algorithm, hash)
) STRICT;

CREATE INDEX idx_artifacts_verification ON artifacts (verification_status);
CREATE INDEX idx_artifacts_root ON artifacts (storage_root_id);
CREATE INDEX idx_artifacts_created ON artifacts (created_at);

CREATE TABLE artifact_references (
    id          TEXT PRIMARY KEY NOT NULL,
    artifact_id TEXT NOT NULL REFERENCES artifacts (id) ON DELETE CASCADE,
    owner_type  TEXT NOT NULL,
    owner_id    TEXT NOT NULL,
    purpose     TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    UNIQUE (artifact_id, owner_type, owner_id, purpose)
) STRICT;

CREATE INDEX idx_artifact_references_artifact ON artifact_references (artifact_id);
CREATE INDEX idx_artifact_references_owner ON artifact_references (owner_type, owner_id);

CREATE TABLE artifact_verifications (
    id            TEXT PRIMARY KEY NOT NULL,
    artifact_id   TEXT NOT NULL REFERENCES artifacts (id) ON DELETE CASCADE,
    algorithm     TEXT NOT NULL,
    expected_hash TEXT NOT NULL,
    actual_hash   TEXT,
    size_ok       INTEGER NOT NULL CHECK (size_ok IN (0, 1)),
    status        TEXT NOT NULL,
    checked_at    INTEGER NOT NULL,
    error         TEXT
) STRICT;

CREATE INDEX idx_artifact_verifications_artifact ON artifact_verifications (artifact_id, checked_at);

CREATE TABLE storage_migrations (
    id             TEXT PRIMARY KEY NOT NULL,
    source_root_id TEXT NOT NULL REFERENCES storage_roots (id) ON DELETE RESTRICT,
    target_root_id TEXT NOT NULL REFERENCES storage_roots (id) ON DELETE RESTRICT,
    status         TEXT NOT NULL,
    moved_files    INTEGER NOT NULL DEFAULT 0 CHECK (moved_files >= 0),
    moved_bytes    INTEGER NOT NULL DEFAULT 0 CHECK (moved_bytes >= 0),
    created_at     INTEGER NOT NULL,
    started_at     INTEGER,
    finished_at    INTEGER,
    error          TEXT
) STRICT;

CREATE INDEX idx_storage_migrations_status ON storage_migrations (status);

CREATE TABLE download_sessions (
    id               TEXT PRIMARY KEY NOT NULL,
    owner_type       TEXT NOT NULL,
    owner_id         TEXT NOT NULL,
    status           TEXT NOT NULL,
    total_tasks      INTEGER NOT NULL DEFAULT 0 CHECK (total_tasks >= 0),
    completed_tasks  INTEGER NOT NULL DEFAULT 0 CHECK (completed_tasks >= 0),
    total_bytes      INTEGER CHECK (total_bytes IS NULL OR total_bytes >= 0),
    downloaded_bytes INTEGER NOT NULL DEFAULT 0 CHECK (downloaded_bytes >= 0),
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    finished_at      INTEGER
) STRICT;

CREATE INDEX idx_download_sessions_owner ON download_sessions (owner_type, owner_id);
CREATE INDEX idx_download_sessions_status ON download_sessions (status);

CREATE TABLE download_tasks (
    id               TEXT PRIMARY KEY NOT NULL,
    session_id       TEXT REFERENCES download_sessions (id) ON DELETE SET NULL,
    url              TEXT NOT NULL,
    destination      TEXT NOT NULL UNIQUE,
    expected_size    INTEGER CHECK (expected_size IS NULL OR expected_size >= 0),
    expected_sha1    TEXT,
    expected_sha256  TEXT,
    priority         TEXT NOT NULL,
    state            TEXT NOT NULL,
    downloaded_bytes INTEGER NOT NULL DEFAULT 0 CHECK (downloaded_bytes >= 0),
    attempts         INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    started_at       INTEGER,
    completed_at     INTEGER,
    last_error       TEXT
) STRICT;

CREATE INDEX idx_download_tasks_state ON download_tasks (state, priority);
CREATE INDEX idx_download_tasks_session ON download_tasks (session_id);

CREATE TABLE runtimes (
    id                  TEXT PRIMARY KEY NOT NULL,
    vendor              TEXT NOT NULL,
    version             TEXT NOT NULL,
    major               INTEGER NOT NULL CHECK (major > 0),
    arch                TEXT NOT NULL,
    os                  TEXT NOT NULL,
    image_type          TEXT NOT NULL,
    source              TEXT NOT NULL,
    path                TEXT NOT NULL,
    storage_root_id     TEXT REFERENCES storage_roots (id) ON DELETE RESTRICT,
    verification_status TEXT NOT NULL,
    verified_at         INTEGER,
    created_at          INTEGER NOT NULL,
    UNIQUE (vendor, version, arch, os, image_type)
) STRICT;

CREATE INDEX idx_runtimes_target ON runtimes (major, arch, os);

CREATE TABLE runtime_references (
    id         TEXT PRIMARY KEY NOT NULL,
    runtime_id TEXT NOT NULL REFERENCES runtimes (id) ON DELETE CASCADE,
    owner_type TEXT NOT NULL,
    owner_id   TEXT NOT NULL,
    purpose    TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE (runtime_id, owner_type, owner_id, purpose)
) STRICT;

CREATE INDEX idx_runtime_references_runtime ON runtime_references (runtime_id);
CREATE INDEX idx_runtime_references_owner ON runtime_references (owner_type, owner_id);

CREATE TABLE installations (
    id             TEXT PRIMARY KEY NOT NULL,
    instance_id    TEXT REFERENCES instances (id) ON DELETE CASCADE,
    kind           TEXT NOT NULL,
    game_version   TEXT NOT NULL,
    loader_id      TEXT,
    loader_version TEXT,
    state          TEXT NOT NULL,
    generation     INTEGER NOT NULL CHECK (generation >= 0),
    plan_json      TEXT,
    staging_path   TEXT,
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL,
    started_at     INTEGER,
    finished_at    INTEGER,
    error          TEXT
) STRICT;

CREATE INDEX idx_installations_instance ON installations (instance_id, created_at);
CREATE INDEX idx_installations_state ON installations (state);

CREATE TABLE installation_steps (
    id              TEXT PRIMARY KEY NOT NULL,
    installation_id TEXT NOT NULL REFERENCES installations (id) ON DELETE CASCADE,
    ordinal         INTEGER NOT NULL CHECK (ordinal >= 0),
    kind            TEXT NOT NULL,
    state           TEXT NOT NULL,
    payload_json    TEXT,
    attempts        INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    created_at      INTEGER NOT NULL,
    started_at      INTEGER,
    finished_at     INTEGER,
    error           TEXT,
    UNIQUE (installation_id, ordinal)
) STRICT;

CREATE INDEX idx_installation_steps_state ON installation_steps (installation_id, state);

CREATE TABLE installation_transactions (
    id              TEXT PRIMARY KEY NOT NULL,
    installation_id TEXT NOT NULL REFERENCES installations (id) ON DELETE CASCADE,
    generation      INTEGER NOT NULL CHECK (generation >= 0),
    state           TEXT NOT NULL,
    journal_path    TEXT,
    created_at      INTEGER NOT NULL,
    finished_at     INTEGER,
    error           TEXT,
    UNIQUE (installation_id, generation)
) STRICT;

CREATE INDEX idx_installation_transactions_state ON installation_transactions (installation_id, state);

CREATE TABLE metadata_cache (
    cache_key     TEXT PRIMARY KEY NOT NULL,
    source        TEXT NOT NULL,
    payload_json  TEXT NOT NULL,
    etag          TEXT,
    last_modified TEXT,
    fetched_at    INTEGER NOT NULL,
    expires_at    INTEGER NOT NULL,
    size_bytes    INTEGER CHECK (size_bytes IS NULL OR size_bytes >= 0)
) STRICT;

CREATE INDEX idx_metadata_cache_expiry ON metadata_cache (expires_at);
CREATE INDEX idx_metadata_cache_source ON metadata_cache (source);

CREATE TABLE gc_jobs (
    id              TEXT PRIMARY KEY NOT NULL,
    kind            TEXT NOT NULL,
    state           TEXT NOT NULL,
    dry_run         INTEGER NOT NULL DEFAULT 0 CHECK (dry_run IN (0, 1)),
    grace_seconds   INTEGER NOT NULL DEFAULT 86400 CHECK (grace_seconds >= 0),
    candidate_count INTEGER NOT NULL DEFAULT 0 CHECK (candidate_count >= 0),
    deleted_count   INTEGER NOT NULL DEFAULT 0 CHECK (deleted_count >= 0),
    reclaimed_bytes INTEGER NOT NULL DEFAULT 0 CHECK (reclaimed_bytes >= 0),
    report_json     TEXT,
    created_at      INTEGER NOT NULL,
    started_at      INTEGER,
    finished_at     INTEGER,
    error           TEXT
) STRICT;

CREATE INDEX idx_gc_jobs_state ON gc_jobs (state, created_at);
-- at most one GC pass may run at a time; the claim query checks this too
CREATE UNIQUE INDEX idx_gc_jobs_single_runner ON gc_jobs (state) WHERE state = 'running';

CREATE TABLE backup_jobs (
    id          TEXT PRIMARY KEY NOT NULL,
    instance_id TEXT REFERENCES instances (id) ON DELETE SET NULL,
    kind        TEXT NOT NULL,
    state       TEXT NOT NULL,
    destination TEXT NOT NULL,
    size_bytes  INTEGER CHECK (size_bytes IS NULL OR size_bytes >= 0),
    created_at  INTEGER NOT NULL,
    started_at  INTEGER,
    finished_at INTEGER,
    error       TEXT
) STRICT;

CREATE INDEX idx_backup_jobs_instance ON backup_jobs (instance_id, created_at);
CREATE INDEX idx_backup_jobs_state ON backup_jobs (state);
