-- Two workspaces can link the same entity to the same name: each keeps its own
-- edge. The wider key holds for every row the narrower one allowed.
DROP INDEX knowledge_links_unique_edge_idx;
--> statement-breakpoint
CREATE UNIQUE INDEX knowledge_links_unique_edge_idx ON knowledge_links
  (user_id, workspace_id, from_type, from_id, to_ref, link_type) NULLS NOT DISTINCT;
