-- History and file state for the commit engine and the read API.
-- Revisions are bigint. An entry that is still current has valid_to = 9223372036854775807
-- (the largest bigint), so that "present at revision R" is valid_from <= R AND R < valid_to.
-- Paths sort byte-wise (COLLATE "C"), so that "p and everything below it" is one range:
-- path = p OR (path >= p || '/' AND path < p || '0').

-- The newest revision. Exactly one row; committers lock it to keep revisions in order.
CREATE TABLE head (
    only_row boolean PRIMARY KEY DEFAULT true CHECK (only_row),
    rev bigint NOT NULL CHECK (rev >= 0)
);
INSERT INTO head (rev) VALUES (0);

-- The change log. Revision numbers have no gaps: a rejected change takes none.
CREATE TABLE changes (
    rev bigint PRIMARY KEY CHECK (rev > 0),
    base_rev bigint NOT NULL CHECK (base_rev >= 0 AND base_rev < rev),
    author text NOT NULL,
    message text NOT NULL,
    committed_at timestamptz NOT NULL,
    idempotency_key text NOT NULL UNIQUE,
    -- SHA-256 of the request, to tell a retry from a reuse of the key.
    request_digest bytea NOT NULL,
    -- The operations, as sent: [{"op": "put", "path": ..., "hash": ...}, ...].
    ops jsonb NOT NULL
);

-- Files and directories, versioned. A directory exists while it has at least one file
-- beneath it. The root directory has no entry; the parent of a top-level entry is ''.
CREATE TABLE tree_entries (
    path text COLLATE "C" NOT NULL,
    parent text COLLATE "C" NOT NULL,
    name text COLLATE "C" NOT NULL,
    kind text NOT NULL CHECK (kind IN ('file', 'dir')),
    hash text,
    size bigint,
    valid_from bigint NOT NULL,
    valid_to bigint NOT NULL DEFAULT 9223372036854775807,
    PRIMARY KEY (path, valid_from),
    CHECK ((kind = 'file') = (hash IS NOT NULL AND size IS NOT NULL)),
    CHECK (valid_from < valid_to)
);
-- At most one current entry per path, so a path is never both a file and a directory.
CREATE UNIQUE INDEX tree_entries_current_path ON tree_entries (path)
    WHERE valid_to = 9223372036854775807;
CREATE INDEX tree_entries_current_parent ON tree_entries (parent, name)
    WHERE valid_to = 9223372036854775807;
-- Listing a directory at any revision.
CREATE INDEX tree_entries_parent ON tree_entries (parent, name, valid_from);

-- The revision that last created, replaced or deleted each file path, deleted paths
-- included. A change conflicts if a path it touches changed after its base revision.
CREATE TABLE path_changes (
    path text COLLATE "C" PRIMARY KEY,
    changed_rev bigint NOT NULL
);

-- Which file paths each revision touched, for diffs and per-file history.
CREATE TABLE change_files (
    path text COLLATE "C" NOT NULL,
    rev bigint NOT NULL,
    PRIMARY KEY (path, rev)
);
CREATE INDEX change_files_rev ON change_files (rev, path);

-- Which directories each revision touched something beneath, for per-directory history.
CREATE TABLE change_dirs (
    dir text COLLATE "C" NOT NULL,
    rev bigint NOT NULL,
    PRIMARY KEY (dir, rev)
);
