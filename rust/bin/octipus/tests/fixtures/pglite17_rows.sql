-- Rows added to a PGlite (Postgres 17) directory migrated by Octipus v0.2
-- for the legacy import test (tests/embedded.rs, fixture pglite17_data.tar.xz
-- via make-pglite17-fixture.sh): tables with row level security, a vector,
-- jsonb, timestamps and non-ASCII text, in v0.2's schema.
INSERT INTO users (id, username, email, is_admin, preferences, created_at)
VALUES ('00000000-0000-4000-8000-000000000001', 'ada', 'ada@example.test', true,
        '{"theme": "dark", "langs": ["de", "en"]}', '2026-01-02 03:04:05.678');
INSERT INTO organizations (id, slug, name, created_by, metadata)
VALUES ('00000000-0000-4000-8000-000000000002', 'acme', 'Acme Größe ✓',
        '00000000-0000-4000-8000-000000000001', '{"tier": 2}');
INSERT INTO org_members (org_id, user_id, role)
VALUES ('00000000-0000-4000-8000-000000000002', '00000000-0000-4000-8000-000000000001', 'owner');
INSERT INTO embeddings (id, source_type, source_id, content, model, user_id, embedding)
VALUES ('00000000-0000-4000-8000-000000000003', 'document', 'doc-1', 'Hallo Welt — ünïcödé', 'fake',
        '00000000-0000-4000-8000-000000000001', array_fill(0.25::real, ARRAY[768])::vector);
