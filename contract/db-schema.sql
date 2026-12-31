--
-- PostgreSQL database dump
--



SET statement_timeout = 0;
SET lock_timeout = 0;
SET idle_in_transaction_session_timeout = 0;
SET transaction_timeout = 0;
SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SELECT pg_catalog.set_config('search_path', '', false);
SET check_function_bodies = false;
SET xmloption = content;
SET client_min_messages = warning;
SET row_security = off;

--
-- Name: drizzle; Type: SCHEMA; Schema: -; Owner: -
--

CREATE SCHEMA drizzle;


--
-- Name: uuid-ossp; Type: EXTENSION; Schema: -; Owner: -
--

CREATE EXTENSION IF NOT EXISTS "uuid-ossp" WITH SCHEMA public;


--
-- Name: EXTENSION "uuid-ossp"; Type: COMMENT; Schema: -; Owner: -
--

COMMENT ON EXTENSION "uuid-ossp" IS 'generate universally unique identifiers (UUIDs)';


--
-- Name: vector; Type: EXTENSION; Schema: -; Owner: -
--

CREATE EXTENSION IF NOT EXISTS vector WITH SCHEMA public;


--
-- Name: EXTENSION vector; Type: COMMENT; Schema: -; Owner: -
--

COMMENT ON EXTENSION vector IS 'vector data type and ivfflat and hnsw access methods';


--
-- Name: action_type; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.action_type AS ENUM (
    'notify',
    'spawn_agent',
    'webhook',
    'n8n_workflow',
    'execute_tool'
);


--
-- Name: agent_status; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.agent_status AS ENUM (
    'running',
    'completed',
    'failed',
    'stopped'
);


--
-- Name: artifact_source_kind; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.artifact_source_kind AS ENUM (
    'tool',
    'http',
    'rss',
    'mcp',
    'skill_query',
    'toolbox'
);


--
-- Name: artifact_source_status; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.artifact_source_status AS ENUM (
    'ok',
    'error',
    'pending'
);


--
-- Name: artifact_type; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.artifact_type AS ENUM (
    'dashboard',
    'table',
    'rss',
    'news',
    'html'
);


--
-- Name: artifact_visibility; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.artifact_visibility AS ENUM (
    'private',
    'workspace',
    'signed',
    'public'
);


--
-- Name: audit_action; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.audit_action AS ENUM (
    'login',
    'logout',
    'login_failed',
    'session_created',
    'session_completed',
    'message_sent',
    'tool_executed',
    'permission_requested',
    'permission_granted',
    'permission_denied',
    'credential_accessed',
    'credential_created',
    'credential_updated',
    'credential_deleted',
    'settings_changed',
    'user_created',
    'user_updated',
    'user_deleted',
    'agent_spawned',
    'agent_completed',
    'agent_failed',
    'hook_triggered',
    'mcp_connected',
    'mcp_disconnected',
    'gateway_connection_open',
    'gateway_connection_close',
    'gateway_auth_success',
    'gateway_auth_failure',
    'gateway_rate_limit',
    'gateway_connection_rejected',
    'api_request',
    'task_mutated',
    'knowledge_install_access',
    'space_created',
    'space_updated',
    'space_archived',
    'space_purged',
    'space_member_added',
    'space_member_role_changed',
    'space_member_removed',
    'space_invite_created',
    'space_invite_revoked',
    'space_invite_accepted',
    'space_content_changed',
    'personal_model_changed',
    'space_joined_remote',
    'space_left_remote',
    'federation_instance_blocked',
    'federation_instance_unblocked',
    'remote_space_joined',
    'remote_space_left',
    'workspace_deleted'
);


--
-- Name: credential_type; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.credential_type AS ENUM (
    'api_key',
    'oauth_token',
    'password',
    'ssh_key',
    'certificate',
    'other',
    'login'
);


--
-- Name: document_status; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.document_status AS ENUM (
    'queued',
    'processing',
    'completed',
    'failed'
);


--
-- Name: execution_source; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.execution_source AS ENUM (
    'hook',
    'recurring_task',
    'manual_test'
);


--
-- Name: execution_status; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.execution_status AS ENUM (
    'success',
    'error',
    'skipped'
);


--
-- Name: message_role; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.message_role AS ENUM (
    'system',
    'user',
    'assistant',
    'tool'
);


--
-- Name: permission_level; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.permission_level AS ENUM (
    'ALLOW',
    'ASK',
    'DENY'
);


--
-- Name: pipeline_edge_condition; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.pipeline_edge_condition AS ENUM (
    'always',
    'qa_pass',
    'qa_fail',
    'audit_gate_failed',
    'loop_body',
    'loop_done',
    'on_error'
);


--
-- Name: pipeline_node_kind; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.pipeline_node_kind AS ENUM (
    'step',
    'foreach',
    'human'
);


--
-- Name: pipeline_status; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.pipeline_status AS ENUM (
    'planning',
    'running',
    'paused',
    'awaiting_approval',
    'completed',
    'failed',
    'stopped'
);


--
-- Name: plan_item_status; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.plan_item_status AS ENUM (
    'pending',
    'running',
    'done',
    'failed',
    'skipped'
);


--
-- Name: run_event_subject; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.run_event_subject AS ENUM (
    'swarm_node',
    'pipeline_node',
    'plan_item',
    'tool',
    'pipeline'
);


--
-- Name: run_event_type; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.run_event_type AS ENUM (
    'spawn',
    'result',
    'cancel',
    'reconcile',
    'node_entered',
    'node_completed',
    'node_failed',
    'edge_traversed',
    'item_started',
    'item_finished',
    'tool_call',
    'node_tokens',
    'budget_exhausted',
    'lane'
);


--
-- Name: session_status; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.session_status AS ENUM (
    'active',
    'paused',
    'completed',
    'failed'
);


--
-- Name: skill_proposal_kind; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.skill_proposal_kind AS ENUM (
    'skill',
    'expert',
    'patch'
);


--
-- Name: skill_proposal_status; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.skill_proposal_status AS ENUM (
    'pending',
    'approved',
    'rejected',
    'promoted',
    'candidate',
    'merged'
);


--
-- Name: stage_status; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.stage_status AS ENUM (
    'pending',
    'running',
    'awaiting_approval',
    'approved',
    'completed',
    'failed',
    'skipped'
);


--
-- Name: swarm_node_kind; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.swarm_node_kind AS ENUM (
    'root',
    'agent',
    'subagent'
);


--
-- Name: swarm_node_status; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.swarm_node_status AS ENUM (
    'running',
    'completed',
    'budget',
    'timeout',
    'denied',
    'tool_error',
    'provider_error',
    'cancelled',
    'concurrency_limit',
    'cache_hit',
    'contract_failed'
);


--
-- Name: trajectory_outcome; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.trajectory_outcome AS ENUM (
    'success',
    'failure',
    'partial',
    'cancelled'
);


--
-- Name: trigger_type; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.trigger_type AS ENUM (
    'message_received',
    'agent_started',
    'agent_completed',
    'agent_failed',
    'tool_executed',
    'permission_requested',
    'schedule',
    'webhook',
    'heartbeat'
);


--
-- Name: vault_scope; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.vault_scope AS ENUM (
    'system',
    'user',
    'workspace',
    'space'
);


--
-- Name: verification_kind; Type: TYPE; Schema: public; Owner: -
--

CREATE TYPE public.verification_kind AS ENUM (
    'qa_verdict',
    'schema_gate',
    'pre_verify',
    'adhoc',
    'side_effect',
    'audit_coverage'
);


--
-- Name: companion_admit_execution(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.companion_admit_execution() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
 IF NEW.status='running' AND (TG_OP='INSERT' OR OLD.status IS DISTINCT FROM NEW.status) THEN
  PERFORM id FROM companion_admission_mutex WHERE id='activation' FOR SHARE;
  IF EXISTS(SELECT 1 FROM companion_activations WHERE status='launched') THEN
   RAISE EXCEPTION 'Octipus activation is in progress; no new execution was started. The request remains in conversation history.';
  END IF;
 END IF;
 RETURN NEW;
END; $$;


--
-- Name: companion_observe_execution(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.companion_observe_execution() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE changed boolean; target_session uuid; actor_user text; actor_workspace uuid;
BEGIN
 IF TG_TABLE_NAME = 'pipelines' THEN
   changed := OLD.status IS DISTINCT FROM NEW.status OR OLD.current_node_key IS DISTINCT FROM NEW.current_node_key
     OR OLD.metadata->'environmentBlock' IS DISTINCT FROM NEW.metadata->'environmentBlock'
     OR OLD.metadata->'pendingDecision' IS DISTINCT FROM NEW.metadata->'pendingDecision'
     OR OLD.metadata->'pendingApproval' IS DISTINCT FROM NEW.metadata->'pendingApproval'
     OR OLD.metadata->'permissionProfile' IS DISTINCT FROM NEW.metadata->'permissionProfile';
   target_session := NEW.session_id;
   actor_user := NEW.user_id::text; actor_workspace := NEW.workspace_id;
 ELSIF TG_TABLE_NAME = 'sessions' THEN
   changed := OLD.status IS DISTINCT FROM NEW.status;
   target_session := NEW.id;
   actor_user := NEW.user_id::text; actor_workspace := NEW.workspace_id;
 ELSIF TG_TABLE_NAME = 'companion_actions' THEN
   changed := OLD.status IS DISTINCT FROM NEW.status;
   target_session := NEW.session_id;
   SELECT user_id::text,workspace_id INTO actor_user,actor_workspace FROM companion_goals WHERE id=NEW.goal_id;
 ELSE
   IF TG_TABLE_NAME = 'agents' AND NEW.parent_agent_id IS NOT NULL THEN RETURN NEW; END IF;
   changed := OLD.status IS DISTINCT FROM NEW.status;
   target_session := NEW.session_id;
   actor_user := NEW.user_id::text; actor_workspace := NEW.workspace_id;
 END IF;
 IF NOT changed THEN RETURN NEW; END IF;
 INSERT INTO companion_events(goal_id,session_id,kind,source_id,state)
 SELECT DISTINCT g.id,target_session,TG_TABLE_NAME,NEW.id::text,NEW.status::text
 FROM companion_goals g JOIN companion_session_links l ON l.goal_id=g.id
 JOIN sessions s ON s.id=l.session_id
 WHERE l.session_id=target_session AND l.active AND g.state IN ('queued','active','waiting','needs_decision')
   AND g.user_id=s.user_id AND g.workspace_id=s.workspace_id AND s.kind='chat' AND s.group_channel_id IS NULL
   AND g.user_id::text=actor_user AND g.workspace_id=actor_workspace
   AND (TG_TABLE_NAME <> 'pipelines' OR l.pipeline_id IS NULL OR l.pipeline_id::text=NEW.id::text);
 RETURN NEW;
END $$;


--
-- Name: companion_observe_goal(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.companion_observe_goal() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
 IF TG_OP = 'UPDATE' AND OLD.state IS NOT DISTINCT FROM NEW.state THEN RETURN NEW; END IF;
 INSERT INTO companion_events(goal_id,kind,source_id,state) VALUES (NEW.id,'goal',NEW.id::text,NEW.state);
 RETURN NEW;
END $$;


--
-- Name: delete_personal_spend_budgets(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.delete_personal_spend_budgets() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN DELETE FROM spend_budgets WHERE user_id = OLD.id AND scope_kind NOT IN ('space','space_member'); RETURN OLD; END $$;


--
-- Name: delete_session_tool_actions(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.delete_session_tool_actions() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  DELETE FROM tool_actions WHERE session_id = OLD.id::text;
  RETURN OLD;
END;
$$;


--
-- Name: delete_skill_topic_assignments(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.delete_skill_topic_assignments() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN DELETE FROM skill_topic_assignments WHERE skill_id = OLD.id; RETURN OLD; END $$;


--
-- Name: delete_user_tool_actions(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.delete_user_tool_actions() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  DELETE FROM tool_actions WHERE user_id = OLD.id::text;
  RETURN OLD;
END;
$$;


--
-- Name: keep_deleted_session_level(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.keep_deleted_session_level() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  INSERT INTO deleted_session_levels (session_id, protection_level)
  VALUES (OLD.id, greatest(OLD.protection_level, 1))
  ON CONFLICT (session_id) DO UPDATE
    SET protection_level = greatest(deleted_session_levels.protection_level, EXCLUDED.protection_level);
  RETURN NULL;
END
$$;


--
-- Name: record_session_file_product(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.record_session_file_product() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    INSERT INTO session_file_products (session_id, path, action, first_event_id, event_id)
    SELECT id, NEW.data->>'path', COALESCE(NEW.data->>'action', 'write'), NEW.id, NEW.id
    FROM sessions
    WHERE id = NEW.session_id::uuid
    FOR KEY SHARE
    ON CONFLICT (session_id, path) DO UPDATE
        SET action = EXCLUDED.action, event_id = EXCLUDED.event_id
        WHERE EXCLUDED.event_id > session_file_products.event_id;
    RETURN NEW;
END;
$$;


--
-- Name: space_change_call_guard(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.space_change_call_guard() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
  moving text[] := ARRAY['state', 'result', 'answer_level', 'started_at', 'finished_at'];
BEGIN
  IF to_jsonb(NEW) - moving IS DISTINCT FROM to_jsonb(OLD) - moving THEN
    RAISE EXCEPTION 'The content of a proposed change cannot be changed';
  END IF;
  IF NEW.state <> OLD.state AND NOT (OLD.state || '>' || NEW.state = ANY (ARRAY[
      'pending>started', 'started>done', 'started>failed', 'started>unclear'])) THEN
    RAISE EXCEPTION 'A call cannot go from % to %', OLD.state, NEW.state;
  END IF;
  RETURN NEW;
END $$;


--
-- Name: space_change_guard(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.space_change_guard() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
  moving text[] := ARRAY['requester_id', 'state', 'state_reason', 'decided_by', 'decided_at', 'comment', 'lease',
    'lease_until', 'finished_at', 'told_at', 'resolved_by', 'resolved_at', 'happened', 'resolution_note'];
BEGIN
  IF to_jsonb(NEW) - moving IS DISTINCT FROM to_jsonb(OLD) - moving
     OR (NEW.requester_id IS DISTINCT FROM OLD.requester_id AND NEW.requester_id IS NOT NULL)
     OR (OLD.decided_at IS NOT NULL AND (NEW.decided_at, NEW.comment) IS DISTINCT FROM (OLD.decided_at, OLD.comment))
     OR (OLD.decided_at IS NOT NULL AND NEW.decided_by IS DISTINCT FROM OLD.decided_by AND NEW.decided_by IS NOT NULL) THEN
    RAISE EXCEPTION 'The content of a proposed change cannot be changed';
  END IF;
  IF NEW.state <> OLD.state AND NOT (OLD.state || '>' || NEW.state = ANY (ARRAY[
      'waiting>approved', 'waiting>rejected', 'waiting>returned', 'waiting>withdrawn', 'waiting>expired',
      'waiting>stopped', 'approved>running', 'approved>stopped', 'running>approved', 'running>done',
      'running>failed', 'running>unclear', 'running>stopped'])) THEN
    RAISE EXCEPTION 'A change cannot go from % to %', OLD.state, NEW.state;
  END IF;
  RETURN NEW;
END $$;


--
-- Name: task_state_notify(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.task_state_notify() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  PERFORM pg_notify(
    'task_state_' || NEW.session_id::text,
    json_build_object(
      'id',         NEW.id,
      'status',     NEW.status,
      'owner',      NEW.owner_agent,
      'task_kind',  NEW.task_kind,
      'updated_at', NEW.updated_at
    )::text
  );
  RETURN NEW;
END;
$$;


--
-- Name: unsettle_session(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.unsettle_session() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  NEW.settled_at = NULL;
  RETURN NEW;
END $$;


--
-- Name: update_updated_at_column(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.update_updated_at_column() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    NEW.updated_at = NOW();
    RETURN NEW;
END;
$$;


--
-- Name: workspace_member_is_remote(uuid); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.workspace_member_is_remote(uid uuid) RETURNS boolean
    LANGUAGE sql STABLE
    AS $$
  SELECT EXISTS (SELECT 1 FROM users WHERE id = uid AND kind = 'remote')
$$;


SET default_tablespace = '';

SET default_table_access_method = heap;

--
-- Name: __drizzle_migrations; Type: TABLE; Schema: drizzle; Owner: -
--

CREATE TABLE drizzle.__drizzle_migrations (
    id integer NOT NULL,
    hash text NOT NULL,
    created_at bigint
);


--
-- Name: __drizzle_migrations_id_seq; Type: SEQUENCE; Schema: drizzle; Owner: -
--

CREATE SEQUENCE drizzle.__drizzle_migrations_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
-- Name: __drizzle_migrations_id_seq; Type: SEQUENCE OWNED BY; Schema: drizzle; Owner: -
--

ALTER SEQUENCE drizzle.__drizzle_migrations_id_seq OWNED BY drizzle.__drizzle_migrations.id;


--
-- Name: agent_approvals; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.agent_approvals (
    id uuid NOT NULL,
    user_id uuid NOT NULL,
    session_id uuid,
    agent_id text NOT NULL,
    boot_id text NOT NULL,
    summary text NOT NULL,
    question text NOT NULL,
    options jsonb,
    status text DEFAULT 'pending'::text NOT NULL,
    response text,
    resolved_by uuid,
    resolved_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT agent_approvals_status_check CHECK ((status = ANY (ARRAY['pending'::text, 'approved'::text, 'denied'::text, 'expired'::text])))
);


--
-- Name: agent_events; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.agent_events (
    id integer NOT NULL,
    agent_id text NOT NULL,
    session_id text NOT NULL,
    type text NOT NULL,
    data jsonb DEFAULT '{}'::jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    user_id text,
    workspace_id uuid,
    run_id text
);

ALTER TABLE ONLY public.agent_events FORCE ROW LEVEL SECURITY;


--
-- Name: agent_events_id_seq; Type: SEQUENCE; Schema: public; Owner: -
--

CREATE SEQUENCE public.agent_events_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
-- Name: agent_events_id_seq; Type: SEQUENCE OWNED BY; Schema: public; Owner: -
--

ALTER SEQUENCE public.agent_events_id_seq OWNED BY public.agent_events.id;


--
-- Name: agents; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.agents (
    id text NOT NULL,
    session_id uuid NOT NULL,
    user_id text NOT NULL,
    role text DEFAULT 'general'::text NOT NULL,
    model text DEFAULT ''::text NOT NULL,
    topic text DEFAULT ''::text NOT NULL,
    status public.agent_status DEFAULT 'running'::public.agent_status NOT NULL,
    iterations integer DEFAULT 0,
    total_tokens integer DEFAULT 0,
    duration_ms integer,
    error text,
    tool_calls jsonb DEFAULT '[]'::jsonb,
    metadata jsonb DEFAULT '{}'::jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    completed_at timestamp with time zone,
    parent_agent_id text,
    swarm_node_id text,
    workspace_id uuid,
    billable_tokens integer,
    funding text DEFAULT 'own'::text NOT NULL,
    source text,
    origin jsonb
);

ALTER TABLE ONLY public.agents FORCE ROW LEVEL SECURITY;


--
-- Name: api_tokens; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.api_tokens (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    name text NOT NULL,
    token_hash text NOT NULL,
    prefix text NOT NULL,
    scopes text[] DEFAULT '{}'::text[] NOT NULL,
    metadata jsonb DEFAULT '{}'::jsonb,
    expires_at timestamp with time zone,
    last_used_at timestamp with time zone,
    revoked_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

ALTER TABLE ONLY public.api_tokens FORCE ROW LEVEL SECURITY;


--
-- Name: artifact_agent_refresh; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.artifact_agent_refresh (
    artifact_id uuid NOT NULL,
    owner_user_id uuid NOT NULL,
    instruction text NOT NULL,
    instruction_set_by text DEFAULT 'owner'::text NOT NULL,
    interval_minutes integer,
    schedule_chain text,
    next_run_at timestamp with time zone,
    schedule_disabled_reason text,
    schedule_set_at timestamp with time zone,
    session_id uuid,
    run_started_at timestamp with time zone,
    last_attempt_at timestamp with time zone,
    last_outcome text,
    last_error text,
    last_success_at timestamp with time zone,
    consecutive_failures integer DEFAULT 0 NOT NULL,
    last_page_hash text,
    last_version_id uuid,
    pending_version_id uuid,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: artifact_data_snapshots; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.artifact_data_snapshots (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    source_id uuid NOT NULL,
    payload_json jsonb NOT NULL,
    captured_at timestamp with time zone DEFAULT now() NOT NULL,
    ttl_seconds integer DEFAULT 0 NOT NULL
);


--
-- Name: artifact_data_sources; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.artifact_data_sources (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    artifact_id uuid NOT NULL,
    name text NOT NULL,
    kind public.artifact_source_kind NOT NULL,
    config_json jsonb DEFAULT '{}'::jsonb NOT NULL,
    refresh_seconds integer DEFAULT 300 NOT NULL,
    principal_id text NOT NULL,
    last_run_at timestamp with time zone,
    last_status public.artifact_source_status DEFAULT 'pending'::public.artifact_source_status NOT NULL,
    last_error text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    tool_id text,
    paused_at timestamp with time zone,
    paused_reason text
);


--
-- Name: artifact_exports; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.artifact_exports (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    artifact_id uuid NOT NULL,
    export_id text NOT NULL,
    tool_id text NOT NULL,
    bind_json jsonb DEFAULT '{}'::jsonb NOT NULL,
    params_json jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: artifact_share_links; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.artifact_share_links (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    artifact_id uuid NOT NULL,
    token_hash text NOT NULL,
    scope_json jsonb DEFAULT '{}'::jsonb NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    created_by_user_id uuid NOT NULL,
    revoked_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: artifact_transforms; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.artifact_transforms (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    artifact_id uuid NOT NULL,
    name text NOT NULL,
    tool_id text NOT NULL,
    input_name text NOT NULL,
    params_json jsonb DEFAULT '{}'::jsonb NOT NULL,
    "position" integer DEFAULT 0 NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: artifact_versions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.artifact_versions (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    artifact_id uuid NOT NULL,
    html_template text DEFAULT ''::text NOT NULL,
    js_bundle_sha256 text,
    css text DEFAULT ''::text NOT NULL,
    schema_json text DEFAULT '{}'::text NOT NULL,
    change_summary text DEFAULT ''::text NOT NULL,
    created_by_user_id uuid,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: artifact_widgets; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.artifact_widgets (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    artifact_id uuid NOT NULL,
    slot text NOT NULL,
    tool_id text NOT NULL,
    bind_json jsonb DEFAULT '{}'::jsonb NOT NULL,
    params_json jsonb DEFAULT '{}'::jsonb NOT NULL,
    "position" integer DEFAULT 0 NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: artifacts; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.artifacts (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    slug text NOT NULL,
    workspace_id uuid NOT NULL,
    created_by_user_id uuid NOT NULL,
    created_by_agent_id text,
    title text NOT NULL,
    type public.artifact_type NOT NULL,
    visibility public.artifact_visibility DEFAULT 'workspace'::public.artifact_visibility NOT NULL,
    current_version_id uuid,
    allowed_embed_origins jsonb DEFAULT '[]'::jsonb NOT NULL,
    metadata jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    deleted_at timestamp with time zone,
    network text DEFAULT 'default'::text NOT NULL,
    last_viewed_at timestamp with time zone,
    CONSTRAINT artifacts_network_chk CHECK ((network = ANY (ARRAY['default'::text, 'none'::text])))
);


--
-- Name: audit_log; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_log (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    user_id text,
    action public.audit_action NOT NULL,
    resource_type text,
    resource_id text,
    details jsonb DEFAULT '{}'::jsonb,
    ip_address inet,
    user_agent text,
    channel_type text,
    session_id uuid,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    workspace_id uuid
);


--
-- Name: background_jobs; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.background_jobs (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    seq bigint NOT NULL,
    kind text NOT NULL,
    status text DEFAULT 'queued'::text NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    title text NOT NULL,
    stage text,
    detail text,
    payload jsonb DEFAULT '{}'::jsonb NOT NULL,
    result jsonb,
    result_ref text,
    error text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    started_at timestamp with time zone,
    finished_at timestamp with time zone,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: background_jobs_seq_seq; Type: SEQUENCE; Schema: public; Owner: -
--

CREATE SEQUENCE public.background_jobs_seq_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
-- Name: background_jobs_seq_seq; Type: SEQUENCE OWNED BY; Schema: public; Owner: -
--

ALTER SEQUENCE public.background_jobs_seq_seq OWNED BY public.background_jobs.seq;


--
-- Name: calendar_feeds; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.calendar_feeds (
    user_id uuid NOT NULL,
    token_hash text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    last_read_at timestamp with time zone
);


--
-- Name: capabilities; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.capabilities (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    tool_id text NOT NULL,
    available boolean DEFAULT false NOT NULL,
    degraded boolean DEFAULT false NOT NULL,
    reason text,
    version text,
    path text,
    installer_kind text DEFAULT 'manual'::text NOT NULL,
    metadata jsonb,
    checked_at timestamp with time zone DEFAULT now() NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: case_links; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.case_links (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    case_id uuid NOT NULL,
    entity_type text NOT NULL,
    entity_id uuid NOT NULL,
    role text,
    created_by_user_id uuid,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: cases; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.cases (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    title text NOT NULL,
    kind text,
    status text DEFAULT 'open'::text NOT NULL,
    summary text,
    assignee_user_id uuid,
    source text DEFAULT 'user'::text NOT NULL,
    source_ref jsonb,
    external_key text,
    closed_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    protection_level smallint,
    CONSTRAINT cases_protection_level_check CHECK (((protection_level >= 1) AND (protection_level <= 4)))
);


--
-- Name: channel_deliveries; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.channel_deliveries (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    channel_type text NOT NULL,
    channel_id text NOT NULL,
    content text NOT NULL,
    thread_id text,
    kind text NOT NULL,
    meta jsonb DEFAULT '{}'::jsonb NOT NULL,
    status text DEFAULT 'pending'::text NOT NULL,
    attempts integer DEFAULT 0 NOT NULL,
    next_attempt_at timestamp with time zone DEFAULT now() NOT NULL,
    last_error text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    sent_at timestamp with time zone
);


--
-- Name: channel_identities; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.channel_identities (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    channel_type text NOT NULL,
    external_id text NOT NULL,
    external_handle text,
    metadata jsonb DEFAULT '{}'::jsonb,
    verified_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

ALTER TABLE ONLY public.channel_identities FORCE ROW LEVEL SECURITY;


--
-- Name: channel_link_codes; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.channel_link_codes (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    code text NOT NULL,
    channel_type text NOT NULL,
    external_id text NOT NULL,
    external_handle text,
    expires_at timestamp with time zone NOT NULL,
    redeemed_at timestamp with time zone,
    redeemed_by_user_id uuid,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: cleanup_audit_log; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.cleanup_audit_log (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    triggered_by text DEFAULT 'manual'::text NOT NULL,
    dry_run boolean DEFAULT false NOT NULL,
    max_age_days integer DEFAULT 30 NOT NULL,
    min_content_length integer DEFAULT 50 NOT NULL,
    orphaned_documents integer DEFAULT 0 NOT NULL,
    stale_agent_outputs integer DEFAULT 0 NOT NULL,
    short_entries integer DEFAULT 0 NOT NULL,
    duplicates integer DEFAULT 0 NOT NULL,
    total_removed integer DEFAULT 0 NOT NULL,
    total_before integer,
    total_after integer,
    duration_ms integer,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    user_id uuid,
    workspace_id uuid
);


--
-- Name: compaction_entries; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.compaction_entries (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    session_id uuid NOT NULL,
    parent_entry_id uuid,
    summary text NOT NULL,
    file_ops jsonb DEFAULT '{"read": [], "edited": [], "written": []}'::jsonb NOT NULL,
    user_instructions text,
    tokens_before integer NOT NULL,
    tokens_after integer NOT NULL,
    savings_ratio real NOT NULL,
    messages_summarized integer DEFAULT 0 NOT NULL,
    trigger_reason text,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: companion_actions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_actions (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    goal_id uuid NOT NULL,
    request_key uuid NOT NULL,
    session_id uuid NOT NULL,
    generation text DEFAULT ''::text NOT NULL,
    protection_level integer DEFAULT 1 NOT NULL,
    flow_label jsonb DEFAULT '{}'::jsonb NOT NULL,
    kind text NOT NULL,
    message text NOT NULL,
    status text DEFAULT 'queued'::text NOT NULL,
    lease_token uuid,
    lease_until timestamp with time zone,
    result text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    authority_settings_id uuid,
    authority_revision integer,
    incident_id uuid,
    strategy_index integer,
    token_cap integer,
    attachments jsonb DEFAULT '[]'::jsonb NOT NULL,
    pipeline_id uuid,
    briefing_context_key text,
    basis jsonb,
    CONSTRAINT companion_actions_kind_chk CHECK ((kind = ANY (ARRAY['start_session'::text, 'message_session'::text, 'steer_session'::text, 'resume_pipeline'::text, 'request_briefing'::text]))),
    CONSTRAINT companion_actions_status_check CHECK ((status = ANY (ARRAY['queued'::text, 'running'::text, 'completed'::text, 'failed'::text, 'unknown'::text, 'cancelled'::text])))
);


--
-- Name: companion_activations; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_activations (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    goal_id uuid NOT NULL,
    session_id uuid NOT NULL,
    request_key uuid NOT NULL,
    authority_revision integer NOT NULL,
    binding text NOT NULL,
    root text NOT NULL,
    status text DEFAULT 'queued'::text NOT NULL,
    resume_ids jsonb DEFAULT '[]'::jsonb NOT NULL,
    resume_generations jsonb DEFAULT '{}'::jsonb NOT NULL,
    result text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT companion_activations_status_check CHECK ((status = ANY (ARRAY['queued'::text, 'launched'::text, 'restarted'::text, 'reconciled'::text, 'failed'::text, 'unknown'::text])))
);


--
-- Name: companion_admission_mutex; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_admission_mutex (
    id text NOT NULL
);


--
-- Name: companion_claim_mutex; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_claim_mutex (
    id text NOT NULL
);


--
-- Name: companion_claims; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_claims (
    resource text NOT NULL,
    action_id uuid NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: companion_events; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_events (
    seq bigint NOT NULL,
    goal_id uuid NOT NULL,
    session_id uuid,
    kind text NOT NULL,
    source_id text NOT NULL,
    state text NOT NULL,
    consumed_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: companion_events_seq_seq; Type: SEQUENCE; Schema: public; Owner: -
--

CREATE SEQUENCE public.companion_events_seq_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
-- Name: companion_events_seq_seq; Type: SEQUENCE OWNED BY; Schema: public; Owner: -
--

ALTER SEQUENCE public.companion_events_seq_seq OWNED BY public.companion_events.seq;


--
-- Name: companion_goals; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_goals (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid NOT NULL,
    request_key uuid NOT NULL,
    title text NOT NULL,
    request text NOT NULL,
    outcome text NOT NULL,
    acceptance_criteria jsonb NOT NULL,
    state text DEFAULT 'queued'::text NOT NULL,
    priority integer DEFAULT 0 NOT NULL,
    token_budget integer,
    task_id uuid,
    work_plan_session_id uuid,
    protection_level integer DEFAULT 1 NOT NULL,
    revision integer DEFAULT 0 NOT NULL,
    completion_evidence jsonb DEFAULT '[]'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    completed_at timestamp with time zone,
    source_session_id uuid,
    flow_label jsonb DEFAULT '{}'::jsonb NOT NULL,
    execution_policy jsonb,
    dependencies jsonb DEFAULT '[]'::jsonb NOT NULL,
    attachments jsonb DEFAULT '[]'::jsonb NOT NULL,
    owner_inputs jsonb DEFAULT '[]'::jsonb NOT NULL,
    reviewed_at timestamp with time zone,
    kind text DEFAULT 'goal'::text NOT NULL,
    CONSTRAINT companion_goals_acceptance_chk CHECK (((kind = 'thread'::text) OR ((outcome <> ''::text) AND ((acceptance_criteria -> 0) IS NOT NULL)))),
    CONSTRAINT companion_goals_budget_chk CHECK (((token_budget IS NULL) OR ((token_budget >= 1) AND (token_budget <= 1000000000)))),
    CONSTRAINT companion_goals_kind_chk CHECK ((kind = ANY (ARRAY['goal'::text, 'thread'::text]))),
    CONSTRAINT companion_goals_priority_chk CHECK (((priority >= 0) AND (priority <= 3))),
    CONSTRAINT companion_goals_protection_chk CHECK (((protection_level >= 1) AND (protection_level <= 4))),
    CONSTRAINT companion_goals_state_chk CHECK ((state = ANY (ARRAY['queued'::text, 'active'::text, 'waiting'::text, 'needs_decision'::text, 'paused'::text, 'completed'::text, 'cancelled'::text])))
);


--
-- Name: companion_incidents; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_incidents (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    goal_id uuid NOT NULL,
    session_id uuid NOT NULL,
    fingerprint text NOT NULL,
    category text NOT NULL,
    summary text NOT NULL,
    state text DEFAULT 'observed'::text NOT NULL,
    strategies jsonb DEFAULT '[]'::jsonb NOT NULL,
    evidence_id uuid,
    revision integer DEFAULT 0 NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    attempt_allowance integer DEFAULT 0 NOT NULL,
    attempt_approvals jsonb DEFAULT '[]'::jsonb NOT NULL,
    attempt_limit integer,
    decision_revision integer,
    decision_request_id uuid,
    CONSTRAINT companion_incidents_state_check CHECK ((state = ANY (ARRAY['observed'::text, 'repairing'::text, 'verifying'::text, 'resolved'::text, 'escalated'::text])))
);


--
-- Name: companion_instructions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_instructions (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid NOT NULL,
    goal_id uuid,
    text text NOT NULL,
    quote text NOT NULL,
    source_message_id uuid,
    replaces_id uuid,
    state text DEFAULT 'active'::text NOT NULL,
    retired_reason text,
    valid_until timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    retired_at timestamp with time zone,
    CONSTRAINT companion_instructions_state_chk CHECK ((state = ANY (ARRAY['active'::text, 'retired'::text])))
);


--
-- Name: companion_lookaround; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_lookaround (
    user_id uuid NOT NULL,
    workspace_id uuid NOT NULL,
    enabled boolean DEFAULT false NOT NULL,
    last_run_at timestamp with time zone,
    last_error text
);


--
-- Name: companion_reports; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_reports (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid NOT NULL,
    goal_id uuid,
    matter_key text NOT NULL,
    impact text NOT NULL,
    evidence text NOT NULL,
    material_change text NOT NULL,
    deadline timestamp with time zone,
    message text NOT NULL,
    text_hash text NOT NULL,
    decision text NOT NULL,
    reason text NOT NULL,
    message_id uuid,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    deferred_until timestamp with time zone,
    session_id uuid,
    delivered_at timestamp with time zone,
    no_external boolean DEFAULT false NOT NULL,
    CONSTRAINT companion_reports_decision_chk CHECK ((decision = ANY (ARRAY['delivered'::text, 'sending'::text, 'recorded'::text])))
);


--
-- Name: companion_session_links; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_session_links (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    goal_id uuid NOT NULL,
    session_id uuid NOT NULL,
    pipeline_id uuid,
    purpose text NOT NULL,
    origin text DEFAULT 'adopted'::text NOT NULL,
    ownership text DEFAULT 'owner'::text NOT NULL,
    active boolean DEFAULT true NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    released_at timestamp with time zone,
    CONSTRAINT companion_links_origin_chk CHECK ((origin = ANY (ARRAY['adopted'::text, 'created'::text]))),
    CONSTRAINT companion_links_ownership_chk CHECK ((ownership = ANY (ARRAY['owner'::text, 'observer'::text])))
);


--
-- Name: companion_settings; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_settings (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid NOT NULL,
    enabled boolean DEFAULT false NOT NULL,
    model_name text DEFAULT ''::text NOT NULL,
    autonomy text DEFAULT 'observe'::text NOT NULL,
    options jsonb DEFAULT '{}'::jsonb NOT NULL,
    supervisor_session_id uuid,
    revision integer DEFAULT 0 NOT NULL,
    approved_at timestamp with time zone,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    reconciled_revision integer DEFAULT '-1'::integer NOT NULL,
    CONSTRAINT companion_settings_autonomy_check CHECK ((autonomy = ANY (ARRAY['observe'::text, 'coordinate'::text, 'repair'::text])))
);


--
-- Name: companion_stage_reservations; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_stage_reservations (
    pipeline_id uuid NOT NULL,
    goal_id uuid NOT NULL,
    tokens integer NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: companion_suggestions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_suggestions (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid NOT NULL,
    title text NOT NULL,
    why text NOT NULL,
    ask text NOT NULL,
    link text,
    state text DEFAULT 'open'::text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    decided_at timestamp with time zone,
    CONSTRAINT companion_suggestions_state_check CHECK ((state = ANY (ARRAY['open'::text, 'accepted'::text, 'dismissed'::text, 'expired'::text])))
);


--
-- Name: companion_wakes; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.companion_wakes (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    settings_id uuid NOT NULL,
    session_id uuid NOT NULL,
    generation text DEFAULT ''::text NOT NULL,
    status text NOT NULL,
    event_seqs jsonb NOT NULL,
    lease_token uuid NOT NULL,
    lease_until timestamp with time zone NOT NULL,
    result text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    token_cap integer,
    started_at timestamp with time zone,
    finished_at timestamp with time zone,
    CONSTRAINT companion_wakes_status_check CHECK ((status = ANY (ARRAY['running'::text, 'completed'::text, 'failed'::text, 'unknown'::text])))
);


--
-- Name: conformance_runs; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.conformance_runs (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    models jsonb DEFAULT '[]'::jsonb NOT NULL,
    results jsonb DEFAULT '[]'::jsonb NOT NULL,
    summary jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: contacts; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.contacts (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    kind text DEFAULT 'person'::text NOT NULL,
    name text NOT NULL,
    email text,
    phone text,
    address jsonb,
    organization_id uuid,
    tags text[] DEFAULT '{}'::text[] NOT NULL,
    notes text,
    attributes jsonb DEFAULT '{}'::jsonb NOT NULL,
    external_key text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: context_hooks; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.context_hooks (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    builtin text,
    name text NOT NULL,
    kind text NOT NULL,
    events text[] NOT NULL,
    config jsonb DEFAULT '{}'::jsonb NOT NULL,
    enabled boolean DEFAULT true NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: context_turns; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.context_turns (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    session_id text NOT NULL,
    event text NOT NULL,
    role text,
    channel text,
    agent_id text,
    model text,
    cli boolean,
    hooks jsonb DEFAULT '[]'::jsonb NOT NULL,
    injected_items integer DEFAULT 0 NOT NULL,
    tokens integer DEFAULT 0 NOT NULL,
    latency_ms integer DEFAULT 0 NOT NULL,
    knowledge_tool_calls integer,
    notes_tool_calls integer,
    cited_items integer,
    outcome text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    finished_at timestamp with time zone,
    used_items integer
);


--
-- Name: cost_log; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.cost_log (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    user_id uuid NOT NULL,
    session_id uuid,
    agent_id text,
    model_name text NOT NULL,
    input_tokens integer NOT NULL,
    output_tokens integer NOT NULL,
    total_cost real NOT NULL,
    request_type text,
    metadata jsonb DEFAULT '{}'::jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    cached_input_tokens integer DEFAULT 0 NOT NULL,
    cache_creation_tokens integer DEFAULT 0 NOT NULL,
    workspace_id uuid,
    funding text DEFAULT 'own'::text NOT NULL,
    CONSTRAINT cost_log_funding_chk CHECK ((funding = ANY (ARRAY['own'::text, 'sponsor'::text, 'install'::text])))
);


--
-- Name: deleted_session_levels; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.deleted_session_levels (
    session_id uuid NOT NULL,
    protection_level smallint NOT NULL,
    deleted_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: docker_project_owners; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.docker_project_owners (
    identity text NOT NULL,
    repo_path text NOT NULL,
    user_id text NOT NULL,
    workspace_id text,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: documents; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.documents (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id text NOT NULL,
    filename text NOT NULL,
    original_name text NOT NULL,
    mime_type text NOT NULL,
    size integer NOT NULL,
    category text,
    ocr_text text,
    summary text,
    status public.document_status DEFAULT 'queued'::public.document_status NOT NULL,
    storage_path text NOT NULL,
    metadata jsonb DEFAULT '{}'::jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    processed_at timestamp with time zone,
    workspace_id uuid,
    protection_level smallint,
    CONSTRAINT documents_protection_level_check CHECK (((protection_level >= 1) AND (protection_level <= 4)))
);

ALTER TABLE ONLY public.documents FORCE ROW LEVEL SECURITY;


--
-- Name: email_channel_messages; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.email_channel_messages (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    account_id uuid NOT NULL,
    mail_message_id uuid,
    direction text NOT NULL,
    status text NOT NULL,
    reason text,
    address text,
    user_id uuid,
    message_id_header text,
    thread_key text,
    subject text,
    "references" text,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: email_handled; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.email_handled (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    provider text NOT NULL,
    message_id text NOT NULL,
    status text DEFAULT 'surfaced'::text NOT NULL,
    outcome text,
    note text,
    task_id uuid,
    surfaced_count integer DEFAULT 0 NOT NULL,
    surfaced_at timestamp with time zone,
    handled_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: email_index; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.email_index (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    provider text NOT NULL,
    account text DEFAULT ''::text NOT NULL,
    message_id text NOT NULL,
    thread_id text,
    inbox boolean DEFAULT false NOT NULL,
    sent boolean DEFAULT false NOT NULL,
    drafts boolean DEFAULT false NOT NULL,
    archive boolean DEFAULT false NOT NULL,
    trash boolean DEFAULT false NOT NULL,
    starred boolean DEFAULT false NOT NULL,
    unread boolean DEFAULT false NOT NULL,
    from_name text,
    from_email text DEFAULT ''::text NOT NULL,
    "to" jsonb DEFAULT '[]'::jsonb NOT NULL,
    cc jsonb DEFAULT '[]'::jsonb NOT NULL,
    subject text DEFAULT ''::text NOT NULL,
    snippet text DEFAULT ''::text NOT NULL,
    received_at timestamp with time zone NOT NULL,
    has_attachments boolean,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: email_index_state; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.email_index_state (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    provider text NOT NULL,
    account text DEFAULT ''::text NOT NULL,
    history_id text,
    folders jsonb DEFAULT '{}'::jsonb NOT NULL,
    backfilled_at timestamp with time zone,
    covered_from timestamp with time zone,
    inbox_unread integer,
    last_sync_at timestamp with time zone,
    last_error text,
    failures integer DEFAULT 0 NOT NULL,
    next_sync_at timestamp with time zone DEFAULT now() NOT NULL,
    last_opened_at timestamp with time zone DEFAULT now() NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: email_snoozes; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.email_snoozes (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    provider text NOT NULL,
    account text,
    message_ids jsonb NOT NULL,
    thread_id text,
    from_email text NOT NULL,
    from_name text,
    subject text NOT NULL,
    snippet text NOT NULL,
    wake_at timestamp with time zone NOT NULL,
    attempts integer DEFAULT 0 NOT NULL,
    next_attempt_at timestamp with time zone,
    last_error text,
    given_up_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: email_triage_labels; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.email_triage_labels (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    provider text NOT NULL,
    message_id text NOT NULL,
    from_email text NOT NULL,
    subject text NOT NULL,
    snippet text NOT NULL,
    clef jsonb,
    label_priority text,
    label_category text,
    label_source text,
    label_model text,
    labeled_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    label_rubric text,
    triage jsonb
);


--
-- Name: embeddings; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.embeddings (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    source_id text NOT NULL,
    content text NOT NULL,
    model text NOT NULL,
    metadata jsonb DEFAULT '{}'::jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    content_tsv tsvector GENERATED ALWAYS AS (to_tsvector('english'::regconfig, content)) STORED,
    abstract text,
    overview text,
    user_id uuid,
    workspace_id uuid,
    embedding public.vector NOT NULL,
    purpose text NOT NULL,
    content_sha256 text NOT NULL,
    embedding_version text NOT NULL,
    access_count integer DEFAULT 0 NOT NULL,
    last_accessed_at timestamp with time zone,
    parent_chunk_id uuid,
    section_path text[],
    heading_level smallint,
    doc_id uuid,
    repo_id uuid,
    last_verified_at timestamp with time zone
);

ALTER TABLE ONLY public.embeddings FORCE ROW LEVEL SECURITY;


--
-- Name: eval_runs; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.eval_runs (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    name text NOT NULL,
    model text NOT NULL,
    dataset_name text,
    evaluators jsonb DEFAULT '[]'::jsonb NOT NULL,
    results jsonb DEFAULT '[]'::jsonb NOT NULL,
    summary jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: federation_instances; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.federation_instances (
    instance_id text NOT NULL,
    public_key text NOT NULL,
    status text DEFAULT 'active'::text NOT NULL,
    first_seen timestamp with time zone DEFAULT now() NOT NULL,
    last_seen timestamp with time zone DEFAULT now() NOT NULL,
    blocked_by uuid,
    blocked_at timestamp with time zone,
    CONSTRAINT federation_instances_id_chk CHECK ((instance_id ~ '^[a-z2-7]{26}$'::text)),
    CONSTRAINT federation_instances_status_chk CHECK ((status = ANY (ARRAY['active'::text, 'blocked'::text])))
);


--
-- Name: file_leases; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.file_leases (
    workspace_id uuid NOT NULL,
    path text NOT NULL,
    holder_user_id uuid NOT NULL,
    holder_kind text NOT NULL,
    agent_id text,
    acquired_at timestamp with time zone DEFAULT now() NOT NULL,
    renewed_at timestamp with time zone DEFAULT now() NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    CONSTRAINT file_leases_holder_kind_chk CHECK ((holder_kind = ANY (ARRAY['human'::text, 'agent'::text])))
);


--
-- Name: form_links; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.form_links (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    record_type_id uuid NOT NULL,
    token_hash text NOT NULL,
    created_by_user_id uuid NOT NULL,
    title text NOT NULL,
    intro text,
    case_kind text,
    expires_at timestamp with time zone,
    max_submissions integer,
    submission_count integer DEFAULT 0 NOT NULL,
    revoked_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: group_channel_feedback; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.group_channel_feedback (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    group_channel_id uuid NOT NULL,
    message_id text NOT NULL,
    thread_id text,
    user_id uuid NOT NULL,
    value smallint NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT group_channel_feedback_value_check CHECK ((value = ANY (ARRAY['-1'::integer, 1])))
);


--
-- Name: group_channel_rooms; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.group_channel_rooms (
    group_channel_id uuid NOT NULL,
    thread_id text NOT NULL,
    session_id uuid NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: group_channels; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.group_channels (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    channel_type text NOT NULL,
    channel_id text NOT NULL,
    label text,
    owner_user_id uuid NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    mode text DEFAULT 'mention'::text NOT NULL,
    quiet_hours_start smallint,
    quiet_hours_end smallint,
    timezone text DEFAULT 'UTC'::text NOT NULL,
    max_unprompted_per_day smallint DEFAULT 8 NOT NULL,
    min_minutes_between smallint DEFAULT 60 NOT NULL,
    last_unprompted_at timestamp with time zone,
    unprompted_day text,
    unprompted_count smallint DEFAULT 0 NOT NULL,
    workspace_id uuid,
    listen_in boolean DEFAULT true NOT NULL,
    CONSTRAINT group_channels_mode_check CHECK ((mode = ANY (ARRAY['mention'::text, 'listen'::text, 'proactive'::text])))
);


--
-- Name: heartbeat_checks; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.heartbeat_checks (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    hook_id uuid NOT NULL,
    user_id uuid NOT NULL,
    checked_at timestamp with time zone DEFAULT now() NOT NULL,
    ran boolean NOT NULL,
    reason text,
    ready_tasks integer
);


--
-- Name: hidden_skills; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.hidden_skills (
    user_id text NOT NULL,
    skill_id text NOT NULL
);


--
-- Name: hook_executions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.hook_executions (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    hook_id uuid,
    recurring_task_id uuid,
    source public.execution_source NOT NULL,
    status public.execution_status NOT NULL,
    trigger_type text,
    action_type text,
    result jsonb,
    error text,
    duration_ms integer,
    trigger_context jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    user_id uuid
);

ALTER TABLE ONLY public.hook_executions FORCE ROW LEVEL SECURITY;


--
-- Name: hook_thread_sessions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.hook_thread_sessions (
    hook_id uuid NOT NULL,
    thread_key text NOT NULL,
    session_id uuid NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    last_used_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: hooks; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.hooks (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    user_id uuid NOT NULL,
    name text NOT NULL,
    description text,
    trigger public.trigger_type NOT NULL,
    trigger_config jsonb NOT NULL,
    action public.action_type NOT NULL,
    action_config jsonb NOT NULL,
    conditions jsonb DEFAULT '[]'::jsonb,
    is_enabled boolean DEFAULT true NOT NULL,
    priority integer DEFAULT 0 NOT NULL,
    max_executions integer,
    execution_count integer DEFAULT 0 NOT NULL,
    cooldown_ms integer DEFAULT 0,
    last_executed_at timestamp with time zone,
    metadata jsonb DEFAULT '{}'::jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    next_run_at timestamp with time zone,
    last_error text,
    workspace_id uuid,
    session_id uuid
);

ALTER TABLE ONLY public.hooks FORCE ROW LEVEL SECURITY;


--
-- Name: impersonation_sessions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.impersonation_sessions (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    actor_user_id uuid NOT NULL,
    target_user_id uuid NOT NULL,
    actor_session_hash text NOT NULL,
    started_at timestamp with time zone DEFAULT now() NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    ended_at timestamp with time zone,
    ended_reason text,
    reason text,
    ip_address inet
);

ALTER TABLE ONLY public.impersonation_sessions FORCE ROW LEVEL SECURITY;


--
-- Name: index_backlog; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.index_backlog (
    kind text NOT NULL,
    source_id text NOT NULL,
    owner_user_id uuid NOT NULL,
    workspace_id uuid,
    purpose text,
    metadata jsonb DEFAULT '{}'::jsonb NOT NULL,
    attempts integer DEFAULT 0 NOT NULL,
    last_error text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT index_backlog_kind_check CHECK ((kind = ANY (ARRAY['document'::text, 'note'::text, 'repo'::text])))
);


--
-- Name: inline_ui_blocks; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.inline_ui_blocks (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    session_id uuid NOT NULL,
    run_id text NOT NULL,
    agent_id text,
    requester_id uuid,
    title text NOT NULL,
    height_hint integer DEFAULT 320 NOT NULL,
    css text DEFAULT ''::text NOT NULL,
    html text DEFAULT ''::text NOT NULL,
    js text DEFAULT ''::text NOT NULL,
    scripts boolean NOT NULL,
    tainted boolean DEFAULT false NOT NULL,
    risk text DEFAULT 'normal'::text NOT NULL,
    issues jsonb DEFAULT '[]'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    kind text DEFAULT 'html'::text NOT NULL,
    view jsonb,
    state jsonb,
    CONSTRAINT inline_ui_blocks_kind_chk CHECK (((kind = ANY (ARRAY['html'::text, 'view'::text])) AND ((kind = 'html'::text) OR (view IS NOT NULL)))),
    CONSTRAINT inline_ui_blocks_risk_chk CHECK ((risk = ANY (ARRAY['normal'::text, 'high'::text])))
);


--
-- Name: knowledge_links; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.knowledge_links (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    from_type text NOT NULL,
    from_id uuid NOT NULL,
    to_type text,
    to_id uuid,
    to_ref text NOT NULL,
    link_type text NOT NULL,
    label text,
    origin text NOT NULL,
    confidence real,
    created_by_agent_id text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: kv_queue; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.kv_queue (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    seq bigint NOT NULL,
    queue text NOT NULL,
    score bigint NOT NULL,
    payload text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: kv_queue_seq_seq; Type: SEQUENCE; Schema: public; Owner: -
--

CREATE SEQUENCE public.kv_queue_seq_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
-- Name: kv_queue_seq_seq; Type: SEQUENCE OWNED BY; Schema: public; Owner: -
--

ALTER SEQUENCE public.kv_queue_seq_seq OWNED BY public.kv_queue.seq;


--
-- Name: kv_store; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.kv_store (
    key text NOT NULL,
    value text NOT NULL,
    expires_at timestamp with time zone
);


--
-- Name: mail_accounts; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.mail_accounts (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    label text NOT NULL,
    address text NOT NULL,
    display_name text,
    protocol text NOT NULL,
    incoming jsonb NOT NULL,
    outgoing jsonb,
    folder text DEFAULT 'INBOX'::text NOT NULL,
    enabled boolean DEFAULT true NOT NULL,
    local_network boolean DEFAULT false NOT NULL,
    sync_state jsonb DEFAULT '{}'::jsonb NOT NULL,
    last_sync_at timestamp with time zone,
    last_error text,
    failures integer DEFAULT 0 NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    file_attachments boolean DEFAULT false NOT NULL,
    default_protection_level smallint,
    CONSTRAINT mail_accounts_default_protection_level_check CHECK (((default_protection_level >= 1) AND (default_protection_level <= 4)))
);


--
-- Name: mail_messages; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.mail_messages (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    account_id uuid NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    status text NOT NULL,
    remote_id text,
    message_id_header text,
    in_reply_to text,
    "references" text,
    from_address jsonb,
    reply_to jsonb DEFAULT '[]'::jsonb NOT NULL,
    to_addresses jsonb DEFAULT '[]'::jsonb NOT NULL,
    cc_addresses jsonb DEFAULT '[]'::jsonb NOT NULL,
    subject text DEFAULT ''::text NOT NULL,
    snippet text DEFAULT ''::text NOT NULL,
    body_text text DEFAULT ''::text NOT NULL,
    body_html text,
    attachments jsonb DEFAULT '[]'::jsonb NOT NULL,
    unread boolean DEFAULT false NOT NULL,
    date timestamp with time zone DEFAULT now() NOT NULL,
    size integer DEFAULT 0 NOT NULL,
    error text,
    author_id uuid,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    filed_attachments jsonb DEFAULT '[]'::jsonb NOT NULL,
    filing_error text,
    protection_level smallint,
    plugin_source jsonb,
    CONSTRAINT mail_messages_protection_level_check CHECK (((protection_level >= 1) AND (protection_level <= 4)))
);


--
-- Name: mail_raw; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.mail_raw (
    message_id uuid NOT NULL,
    raw bytea NOT NULL
);


--
-- Name: memories; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.memories (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    agent_scope text,
    fact_type text NOT NULL,
    content text NOT NULL,
    embedding public.vector NOT NULL,
    embedding_version text NOT NULL,
    source_message_id uuid,
    confidence real DEFAULT 1.0 NOT NULL,
    valid_until timestamp with time zone,
    superseded_by uuid,
    access_count integer DEFAULT 0 NOT NULL,
    last_accessed_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    source_quote text,
    kind text,
    status text,
    expires_at timestamp with time zone,
    archive_reason text,
    CONSTRAINT memories_archive_reason_check CHECK (((archive_reason IS NULL) OR (archive_reason = ANY (ARRAY['superseded'::text, 'contradicted'::text, 'expired'::text, 'merged'::text, 'stale'::text])))),
    CONSTRAINT memories_kind_check CHECK (((kind IS NULL) OR (kind = ANY (ARRAY['fact'::text, 'preference'::text, 'plan'::text, 'event'::text, 'possession'::text])))),
    CONSTRAINT memories_source_quote_len_check CHECK (((source_quote IS NULL) OR (char_length(source_quote) <= 400))),
    CONSTRAINT memories_status_check CHECK (((status IS NULL) OR (status = ANY (ARRAY['tentative'::text, 'observed'::text, 'stated'::text]))))
);


--
-- Name: memories_active; Type: VIEW; Schema: public; Owner: -
--

CREATE VIEW public.memories_active AS
 SELECT id,
    user_id,
    workspace_id,
    agent_scope,
    fact_type,
    content,
    embedding,
    embedding_version,
    source_message_id,
    confidence,
    valid_until,
    superseded_by,
    access_count,
    last_accessed_at,
    created_at,
    updated_at,
    source_quote,
    kind,
    status,
    expires_at,
    archive_reason
   FROM public.memories
  WHERE ((superseded_by IS NULL) AND ((valid_until IS NULL) OR (valid_until > now())) AND ((expires_at IS NULL) OR (expires_at > now())));


--
-- Name: messages; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.messages (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    session_id uuid NOT NULL,
    role public.message_role NOT NULL,
    content text NOT NULL,
    tool_calls jsonb,
    tool_call_id text,
    tool_name text,
    agent_id text,
    metadata jsonb DEFAULT '{}'::jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    author_user_id uuid
);

ALTER TABLE ONLY public.messages FORCE ROW LEVEL SECURITY;


--
-- Name: model_config; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.model_config (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    name text NOT NULL,
    provider text NOT NULL,
    model_id text NOT NULL,
    endpoint text,
    api_key_ref text,
    max_tokens integer DEFAULT 16384 NOT NULL,
    context_window integer DEFAULT 128000 NOT NULL,
    supports_vision boolean DEFAULT false NOT NULL,
    supports_tools boolean DEFAULT true NOT NULL,
    supports_streaming boolean DEFAULT true NOT NULL,
    default_temperature real DEFAULT 0.7,
    default_top_p real DEFAULT 1.0,
    default_max_tokens integer DEFAULT 16384,
    topics text[] DEFAULT '{}'::text[],
    priority integer DEFAULT 0 NOT NULL,
    cost_per_input_token real DEFAULT 0 NOT NULL,
    cost_per_output_token real DEFAULT 0 NOT NULL,
    is_enabled boolean DEFAULT true NOT NULL,
    is_default boolean DEFAULT false NOT NULL,
    metadata jsonb DEFAULT '{}'::jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    topic_roles jsonb DEFAULT '{}'::jsonb,
    org_id uuid,
    owner_user_id uuid,
    supports_audio_input boolean DEFAULT false NOT NULL
);


--
-- Name: monitors; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.monitors (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    session_id uuid NOT NULL,
    generation text,
    role text NOT NULL,
    name text NOT NULL,
    continuation text NOT NULL,
    source jsonb NOT NULL,
    status text DEFAULT 'armed'::text NOT NULL,
    interval_seconds integer NOT NULL,
    deadline timestamp with time zone NOT NULL,
    next_check_at timestamp with time zone DEFAULT now() NOT NULL,
    last_checked_at timestamp with time zone,
    previous jsonb,
    observation jsonb,
    last_error text,
    lease_token uuid,
    lease_until timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT monitors_interval_seconds_check CHECK (((interval_seconds >= 10) AND (interval_seconds <= 3600))),
    CONSTRAINT monitors_status_check CHECK ((status = ANY (ARRAY['armed'::text, 'paused'::text, 'ready'::text, 'delivering'::text, 'completed'::text, 'cancelled'::text, 'blocked'::text])))
);


--
-- Name: note_edit_proposals; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.note_edit_proposals (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    note_id uuid NOT NULL,
    workspace_id uuid NOT NULL,
    user_id uuid NOT NULL,
    session_id uuid,
    agent_id text,
    action text DEFAULT 'edit'::text NOT NULL,
    title text,
    base_body text NOT NULL,
    base_sha256 text NOT NULL,
    body text NOT NULL,
    status text DEFAULT 'pending'::text NOT NULL,
    decided_by uuid,
    decided_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    proposer_key text,
    CONSTRAINT note_edit_proposals_action_chk CHECK ((action = ANY (ARRAY['edit'::text, 'capture'::text, 'meeting'::text, 'archive'::text]))),
    CONSTRAINT note_edit_proposals_status_chk CHECK ((status = ANY (ARRAY['pending'::text, 'accepted'::text, 'rejected'::text, 'stale'::text])))
);


--
-- Name: note_revisions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.note_revisions (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    note_id uuid NOT NULL,
    workspace_id uuid NOT NULL,
    body text NOT NULL,
    body_sha256 text NOT NULL,
    authors uuid[] DEFAULT '{}'::uuid[] NOT NULL,
    on_behalf_of_user_id uuid,
    origin text NOT NULL,
    restored_from uuid,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    tick boolean DEFAULT false NOT NULL,
    CONSTRAINT note_revisions_origin_chk CHECK ((origin = ANY (ARRAY['live'::text, 'external'::text, 'restore'::text, 'proposal'::text])))
);


--
-- Name: notes; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.notes (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    slug text NOT NULL,
    title text NOT NULL,
    body text DEFAULT ''::text NOT NULL,
    body_sha256 text NOT NULL,
    frontmatter jsonb DEFAULT '{}'::jsonb NOT NULL,
    tags text[] DEFAULT '{}'::text[] NOT NULL,
    note_kind text DEFAULT 'note'::text NOT NULL,
    note_date date,
    created_by_agent_id text,
    pinned boolean DEFAULT false NOT NULL,
    archived_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    written_in uuid[] DEFAULT '{}'::uuid[] NOT NULL,
    written_level smallint
);


--
-- Name: notification_destinations; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.notification_destinations (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    org_id uuid,
    channel_type text NOT NULL,
    channel_id text NOT NULL,
    label text,
    created_by uuid,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: notifications; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.notifications (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    user_id uuid NOT NULL,
    type text NOT NULL,
    title text NOT NULL,
    body text,
    metadata jsonb DEFAULT '{}'::jsonb,
    read boolean DEFAULT false NOT NULL,
    delivered_channels text[] DEFAULT '{}'::text[],
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    workspace_id uuid
);

ALTER TABLE ONLY public.notifications FORCE ROW LEVEL SECURITY;


--
-- Name: org_members; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.org_members (
    org_id uuid NOT NULL,
    user_id uuid NOT NULL,
    role text DEFAULT 'member'::text NOT NULL,
    joined_at timestamp with time zone DEFAULT now() NOT NULL
);

ALTER TABLE ONLY public.org_members FORCE ROW LEVEL SECURITY;


--
-- Name: org_sso_config; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.org_sso_config (
    org_id uuid NOT NULL,
    saml_enabled boolean DEFAULT false NOT NULL,
    saml_entity_id text,
    saml_sso_url text,
    saml_x509_cert text,
    saml_attribute_map jsonb DEFAULT '{}'::jsonb NOT NULL,
    scim_enabled boolean DEFAULT false NOT NULL,
    scim_token_vault_ref text,
    metadata jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: organizations; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.organizations (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    slug text NOT NULL,
    name text NOT NULL,
    created_by uuid,
    metadata jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);

ALTER TABLE ONLY public.organizations FORCE ROW LEVEL SECURITY;


--
-- Name: permission_requests; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.permission_requests (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    user_id uuid NOT NULL,
    agent_id text NOT NULL,
    session_id uuid,
    skill_id text NOT NULL,
    action text NOT NULL,
    context jsonb NOT NULL,
    status text DEFAULT 'pending'::text NOT NULL,
    resolved_by uuid,
    resolved_at timestamp with time zone,
    resolution text,
    expires_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    workspace_id uuid
);

ALTER TABLE ONLY public.permission_requests FORCE ROW LEVEL SECURITY;


--
-- Name: pipeline_checkpoints; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.pipeline_checkpoints (
    seq bigint NOT NULL,
    pipeline_id uuid NOT NULL,
    node_key text NOT NULL,
    state jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: pipeline_checkpoints_seq_seq; Type: SEQUENCE; Schema: public; Owner: -
--

CREATE SEQUENCE public.pipeline_checkpoints_seq_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
-- Name: pipeline_checkpoints_seq_seq; Type: SEQUENCE OWNED BY; Schema: public; Owner: -
--

ALTER SEQUENCE public.pipeline_checkpoints_seq_seq OWNED BY public.pipeline_checkpoints.seq;


--
-- Name: pipeline_edges; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.pipeline_edges (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    pipeline_id uuid NOT NULL,
    from_node_key text NOT NULL,
    to_node_key text NOT NULL,
    condition public.pipeline_edge_condition DEFAULT 'always'::public.pipeline_edge_condition NOT NULL,
    max_traversals integer,
    traversals integer DEFAULT 0 NOT NULL,
    ordinal integer DEFAULT 0 NOT NULL
);

ALTER TABLE ONLY public.pipeline_edges FORCE ROW LEVEL SECURITY;


--
-- Name: pipeline_nodes; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.pipeline_nodes (
    id uuid DEFAULT public.uuid_generate_v4() CONSTRAINT pipeline_stages_id_not_null NOT NULL,
    pipeline_id uuid CONSTRAINT pipeline_stages_pipeline_id_not_null NOT NULL,
    name text CONSTRAINT pipeline_stages_name_not_null NOT NULL,
    role text CONSTRAINT pipeline_stages_role_not_null NOT NULL,
    model text,
    skill_ids jsonb DEFAULT '[]'::jsonb,
    system_prompt text CONSTRAINT pipeline_stages_system_prompt_not_null NOT NULL,
    input text DEFAULT ''::text CONSTRAINT pipeline_stages_input_not_null NOT NULL,
    output text,
    worker_agent_id text,
    status public.stage_status DEFAULT 'pending'::public.stage_status CONSTRAINT pipeline_stages_status_not_null NOT NULL,
    requires_approval boolean DEFAULT false CONSTRAINT pipeline_stages_requires_approval_not_null NOT NULL,
    approved_at timestamp with time zone,
    approved_by uuid,
    ordinal integer CONSTRAINT pipeline_stages_stage_index_not_null NOT NULL,
    error text,
    created_at timestamp with time zone DEFAULT now() CONSTRAINT pipeline_stages_created_at_not_null NOT NULL,
    completed_at timestamp with time zone,
    node_key text NOT NULL,
    kind public.pipeline_node_kind DEFAULT 'step'::public.pipeline_node_kind NOT NULL,
    parent_node_key text,
    visits integer DEFAULT 0 NOT NULL,
    tokens_used integer DEFAULT 0 NOT NULL,
    max_tokens integer
);

ALTER TABLE ONLY public.pipeline_nodes FORCE ROW LEVEL SECURITY;


--
-- Name: pipeline_templates; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.pipeline_templates (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    user_id uuid,
    name text NOT NULL,
    description text,
    is_preset boolean DEFAULT false NOT NULL,
    steps jsonb DEFAULT '[]'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    parameters jsonb DEFAULT '[]'::jsonb NOT NULL,
    shipped_hash text
);


--
-- Name: pipelines; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.pipelines (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    root_agent_id text CONSTRAINT pipelines_orchestrator_agent_id_not_null NOT NULL,
    session_id uuid NOT NULL,
    user_id uuid NOT NULL,
    title text NOT NULL,
    type text NOT NULL,
    description text,
    status public.pipeline_status DEFAULT 'planning'::public.pipeline_status NOT NULL,
    summary text,
    metadata jsonb DEFAULT '{}'::jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    completed_at timestamp with time zone,
    workspace_id uuid,
    current_node_key text,
    max_parallel_items integer DEFAULT 1 NOT NULL
);

ALTER TABLE ONLY public.pipelines FORCE ROW LEVEL SECURITY;


--
-- Name: plan_items; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.plan_items (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    pipeline_id uuid NOT NULL,
    ordinal integer NOT NULL,
    title text NOT NULL,
    detail text,
    status public.plan_item_status DEFAULT 'pending'::public.plan_item_status NOT NULL,
    created_by_node_key text,
    created_by_user_id uuid,
    result text,
    error text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    completed_at timestamp with time zone,
    acceptance jsonb,
    depends_on jsonb DEFAULT '[]'::jsonb NOT NULL,
    touches jsonb,
    parallel text DEFAULT 'auto'::text NOT NULL,
    lane jsonb
);

ALTER TABLE ONLY public.plan_items FORCE ROW LEVEL SECURITY;


--
-- Name: plugin_items; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.plugin_items (
    package_name text NOT NULL,
    user_id uuid NOT NULL,
    kind text NOT NULL,
    provider text NOT NULL,
    item_id text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT plugin_items_kind_check CHECK ((kind = ANY (ARRAY['mail_draft'::text, 'calendar_event'::text]))),
    CONSTRAINT plugin_items_provider_check CHECK ((provider = ANY (ARRAY['mail'::text, 'google'::text, 'microsoft'::text])))
);


--
-- Name: plugin_listing_pins; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.plugin_listing_pins (
    registry_url text NOT NULL,
    name text NOT NULL,
    version text NOT NULL,
    content_hash text NOT NULL,
    first_seen_at timestamp with time zone DEFAULT now() NOT NULL,
    signed_by text
);


--
-- Name: plugin_marketplace_keys; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.plugin_marketplace_keys (
    registry_url text NOT NULL,
    version integer NOT NULL,
    generated_at timestamp with time zone NOT NULL,
    body text NOT NULL,
    signature text NOT NULL,
    sha256 text NOT NULL,
    signed_by_root text NOT NULL,
    accepted_at timestamp with time zone DEFAULT now() NOT NULL,
    endorsed_key_ids jsonb DEFAULT '[]'::jsonb NOT NULL
);


--
-- Name: plugin_packages; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.plugin_packages (
    name text NOT NULL,
    version text NOT NULL,
    manifest jsonb NOT NULL,
    enabled boolean DEFAULT false NOT NULL,
    settings jsonb DEFAULT '{}'::jsonb NOT NULL,
    installed_by uuid,
    installed_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    content_hash text,
    signed_by text,
    signature_hash text,
    in_process_approved_hash text,
    in_process_approved_by uuid,
    in_process_approved_at timestamp with time zone,
    approved_host_scopes jsonb,
    approved_contributions_hash text,
    origin jsonb
);


--
-- Name: plugin_registry_state; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.plugin_registry_state (
    registry_url text NOT NULL,
    last_generated_at timestamp with time zone NOT NULL,
    last_index_sha256 text NOT NULL,
    last_signed_by text NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: plugin_revocations; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.plugin_revocations (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    kind text NOT NULL,
    name text,
    version text,
    key_id text,
    reason text DEFAULT ''::text NOT NULL,
    registry_url text NOT NULL,
    signed_by_key text NOT NULL,
    index_generated_at timestamp with time zone NOT NULL,
    first_seen_at timestamp with time zone DEFAULT now() NOT NULL,
    cleared_at timestamp with time zone,
    cleared_by uuid,
    clear_reason text,
    CONSTRAINT plugin_revocations_kind_check CHECK ((kind = ANY (ARRAY['package'::text, 'key'::text]))),
    CONSTRAINT plugin_revocations_shape_chk CHECK ((((kind = 'package'::text) AND (name IS NOT NULL) AND (version IS NOT NULL) AND (key_id IS NULL)) OR ((kind = 'key'::text) AND (key_id IS NOT NULL) AND (name IS NULL) AND (version IS NULL))))
);


--
-- Name: plugin_store; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.plugin_store (
    package_name text NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    key text NOT NULL,
    value jsonb NOT NULL,
    size_bytes integer NOT NULL,
    protection_level smallint DEFAULT 1 NOT NULL,
    version integer DEFAULT 1 NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT plugin_store_protection_level_check CHECK (((protection_level >= 1) AND (protection_level <= 4))),
    CONSTRAINT plugin_store_size_bytes_check CHECK ((size_bytes >= 0)),
    CONSTRAINT plugin_store_version_check CHECK ((version >= 1))
);


--
-- Name: plugin_store_usage; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.plugin_store_usage (
    package_name text NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    bytes bigint DEFAULT 0 NOT NULL,
    entries integer DEFAULT 0 NOT NULL,
    CONSTRAINT plugin_store_usage_bytes_check CHECK ((bytes >= 0)),
    CONSTRAINT plugin_store_usage_entries_check CHECK ((entries >= 0))
);


--
-- Name: plugin_update_notices; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.plugin_update_notices (
    name text NOT NULL,
    version text NOT NULL,
    notified_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: profiles; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.profiles (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    name text NOT NULL,
    relationship text,
    category text DEFAULT 'person'::text NOT NULL,
    facts jsonb DEFAULT '[]'::jsonb,
    user_id uuid NOT NULL,
    is_user_profile boolean DEFAULT false,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: push_tokens; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.push_tokens (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    token text NOT NULL,
    platform text NOT NULL,
    device_name text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    last_seen_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: record_types; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.record_types (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    key text NOT NULL,
    name text NOT NULL,
    description text,
    fields jsonb DEFAULT '[]'::jsonb NOT NULL,
    title_field text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    default_protection_level smallint,
    CONSTRAINT record_types_default_protection_level_check CHECK (((default_protection_level >= 1) AND (default_protection_level <= 4)))
);


--
-- Name: records; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.records (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    type_id uuid NOT NULL,
    title text,
    data jsonb DEFAULT '{}'::jsonb NOT NULL,
    source text DEFAULT 'user'::text NOT NULL,
    source_ref jsonb,
    external_key text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    protection_level smallint,
    CONSTRAINT records_protection_level_check CHECK (((protection_level >= 1) AND (protection_level <= 4)))
);


--
-- Name: recurring_tasks; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.recurring_tasks (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    name text NOT NULL,
    description text,
    cron_expression text NOT NULL,
    timezone text DEFAULT 'UTC'::text,
    action_type text NOT NULL,
    action_config jsonb NOT NULL,
    is_enabled boolean DEFAULT true NOT NULL,
    last_run_at timestamp with time zone,
    next_run_at timestamp with time zone,
    run_count integer DEFAULT 0 NOT NULL,
    last_error text,
    status text DEFAULT 'active'::text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);

ALTER TABLE ONLY public.recurring_tasks FORCE ROW LEVEL SECURITY;


--
-- Name: remote_spaces; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.remote_spaces (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    host_instance_id text NOT NULL,
    host_public_key text NOT NULL,
    host_url text NOT NULL,
    space_id uuid NOT NULL,
    space_name text NOT NULL,
    role text NOT NULL,
    member_handle text NOT NULL,
    agent_answers_when_addressed boolean DEFAULT false NOT NULL,
    joined_at timestamp with time zone DEFAULT now() NOT NULL,
    left_at timestamp with time zone,
    CONSTRAINT remote_spaces_host_chk CHECK ((host_instance_id ~ '^[a-z2-7]{26}$'::text)),
    CONSTRAINT remote_spaces_role_chk CHECK ((role = ANY (ARRAY['editor'::text, 'commenter'::text, 'viewer'::text, 'guest'::text])))
);


--
-- Name: retention_policies; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.retention_policies (
    purpose text NOT NULL,
    max_age_days integer,
    lfu_min_access integer,
    lfu_min_age_days integer,
    notes text,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: roles; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.roles (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    role text NOT NULL,
    tool_ids jsonb DEFAULT '[]'::jsonb NOT NULL,
    default_topic text DEFAULT 'general'::text NOT NULL,
    system_prompt_template text NOT NULL,
    is_system boolean DEFAULT true NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    customized boolean DEFAULT false CONSTRAINT roles_tool_ids_customized_not_null NOT NULL,
    core_tool_ids jsonb DEFAULT '[]'::jsonb,
    read_only boolean DEFAULT false NOT NULL,
    critical_rules jsonb DEFAULT '[]'::jsonb,
    description text,
    display_name text,
    spawns jsonb,
    spawned_by jsonb,
    limits jsonb
);


--
-- Name: room_feedback; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.room_feedback (
    session_id uuid NOT NULL,
    message_id uuid NOT NULL,
    user_id uuid NOT NULL,
    value smallint NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT room_feedback_value_check CHECK ((value = ANY (ARRAY['-1'::integer, 1])))
);


--
-- Name: room_members; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.room_members (
    session_id uuid NOT NULL,
    user_id uuid NOT NULL,
    added_by uuid,
    added_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: room_modes; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.room_modes (
    session_id uuid NOT NULL,
    mode text DEFAULT 'mention'::text NOT NULL,
    quiet_hours_start smallint,
    quiet_hours_end smallint,
    timezone text DEFAULT 'UTC'::text NOT NULL,
    max_unprompted_per_day smallint DEFAULT 8 NOT NULL,
    min_minutes_between smallint DEFAULT 60 NOT NULL,
    last_unprompted_at timestamp with time zone,
    unprompted_day text,
    unprompted_count smallint DEFAULT 0 NOT NULL,
    updated_by uuid,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    last_probe_at timestamp with time zone,
    last_probed_message_id uuid,
    listen_in boolean DEFAULT true NOT NULL,
    CONSTRAINT room_modes_max_unprompted_per_day_check CHECK (((max_unprompted_per_day >= 1) AND (max_unprompted_per_day <= 100))),
    CONSTRAINT room_modes_min_minutes_between_check CHECK (((min_minutes_between >= 0) AND (min_minutes_between <= 1440))),
    CONSTRAINT room_modes_mode_check CHECK ((mode = ANY (ARRAY['mention'::text, 'listen'::text, 'proactive'::text]))),
    CONSTRAINT room_modes_quiet_hours_end_check CHECK (((quiet_hours_end >= 0) AND (quiet_hours_end <= 23))),
    CONSTRAINT room_modes_quiet_hours_start_check CHECK (((quiet_hours_start >= 0) AND (quiet_hours_start <= 23)))
);


--
-- Name: room_reads; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.room_reads (
    session_id uuid NOT NULL,
    user_id uuid NOT NULL,
    last_read_message_id uuid,
    muted boolean DEFAULT false NOT NULL
);


--
-- Name: run_events; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.run_events (
    seq bigint CONSTRAINT swarm_ledger_seq_not_null NOT NULL,
    run_id uuid CONSTRAINT swarm_ledger_root_session_id_not_null NOT NULL,
    subject_id text CONSTRAINT swarm_ledger_node_id_not_null NOT NULL,
    parent_subject_id text,
    event public.run_event_type CONSTRAINT swarm_ledger_event_not_null NOT NULL,
    payload jsonb,
    created_at timestamp with time zone DEFAULT now() CONSTRAINT swarm_ledger_created_at_not_null NOT NULL,
    subject public.run_event_subject DEFAULT 'swarm_node'::public.run_event_subject NOT NULL
);


--
-- Name: scan_folder_files; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.scan_folder_files (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    folder_id uuid NOT NULL,
    key text NOT NULL,
    name text NOT NULL,
    document_id uuid,
    error text,
    filed_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: scan_folders; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.scan_folders (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    label text NOT NULL,
    path text NOT NULL,
    enabled boolean DEFAULT true NOT NULL,
    last_scan_at timestamp with time zone,
    last_error text,
    filed integer DEFAULT 0 NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    default_protection_level smallint,
    CONSTRAINT scan_folders_default_protection_level_check CHECK (((default_protection_level >= 1) AND (default_protection_level <= 4)))
);


--
-- Name: self_changes; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.self_changes (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    session_id uuid NOT NULL,
    kind text NOT NULL,
    summary text NOT NULL,
    target_id text NOT NULL,
    detail jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    undone_at timestamp with time zone,
    CONSTRAINT self_changes_kind_check CHECK ((kind = ANY (ARRAY['memory_added'::text, 'memory_replaced'::text, 'memory_forgotten'::text, 'instruction_saved'::text, 'instruction_retired'::text, 'persona'::text, 'skill'::text])))
);


--
-- Name: session_file_products; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.session_file_products (
    session_id uuid NOT NULL,
    path text NOT NULL COLLATE pg_catalog."C",
    action text NOT NULL,
    first_event_id bigint NOT NULL,
    event_id bigint NOT NULL,
    CONSTRAINT session_file_products_path_check CHECK (((octet_length(path) >= 1) AND (octet_length(path) <= 2000)))
);


--
-- Name: session_followups; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.session_followups (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    session_id uuid NOT NULL,
    owner_id uuid NOT NULL,
    content text NOT NULL,
    has_files boolean DEFAULT false NOT NULL,
    file_refs jsonb DEFAULT '[]'::jsonb NOT NULL,
    mode text DEFAULT 'auto'::text NOT NULL,
    turn_id text,
    spoken boolean DEFAULT false NOT NULL,
    output_mode text,
    source text NOT NULL,
    "position" bigint NOT NULL,
    status text DEFAULT 'pending'::text NOT NULL,
    held_until timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    workspace_id uuid,
    notify boolean DEFAULT false NOT NULL,
    CONSTRAINT session_followups_status_check CHECK ((status = ANY (ARRAY['pending'::text, 'dispatching'::text, 'dispatched'::text, 'cancelled'::text, 'interrupted'::text])))
);


--
-- Name: session_guest_links; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.session_guest_links (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    session_id uuid NOT NULL,
    created_by uuid NOT NULL,
    token_hash text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    revoked_at timestamp with time zone,
    last_read_at timestamp with time zone
);


--
-- Name: session_guest_messages; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.session_guest_messages (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    link_id uuid NOT NULL,
    session_id uuid NOT NULL,
    guest_name text NOT NULL,
    content text NOT NULL,
    status text DEFAULT 'waiting'::text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    decided_at timestamp with time zone,
    CONSTRAINT session_guest_messages_status_check CHECK ((status = ANY (ARRAY['waiting'::text, 'sent'::text, 'dismissed'::text])))
);


--
-- Name: session_instructions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.session_instructions (
    session_id uuid NOT NULL,
    generation text NOT NULL,
    instructions text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: session_pull_requests; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.session_pull_requests (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    session_id uuid NOT NULL,
    repo text NOT NULL,
    number integer NOT NULL,
    source text NOT NULL,
    state text DEFAULT 'open'::text NOT NULL,
    title text,
    head_sha text,
    checked_at timestamp with time zone,
    check_error text,
    next_check_at timestamp with time zone DEFAULT now() NOT NULL,
    merged_at timestamp with time zone,
    returned_at timestamp with time zone,
    merge_applied_at timestamp with time zone,
    merge_outcome text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT session_pull_requests_outcome_chk CHECK ((merge_outcome = ANY (ARRAY['settled'::text, 'kept'::text, 'earlier'::text]))),
    CONSTRAINT session_pull_requests_source_chk CHECK ((source = ANY (ARRAY['agent'::text, 'user'::text]))),
    CONSTRAINT session_pull_requests_state_chk CHECK ((state = ANY (ARRAY['open'::text, 'merged'::text, 'closed'::text])))
);


--
-- Name: session_settle_log; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.session_settle_log (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    session_id uuid NOT NULL,
    action text NOT NULL,
    outcome text NOT NULL,
    detail text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT session_settle_log_action_chk CHECK ((action = ANY (ARRAY['clean_worktrees'::text, 'stop_processes'::text]))),
    CONSTRAINT session_settle_log_outcome_chk CHECK ((outcome = ANY (ARRAY['done'::text, 'skipped'::text, 'failed'::text])))
);


--
-- Name: sessions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.sessions (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    user_id uuid NOT NULL,
    channel_type text NOT NULL,
    channel_id text NOT NULL,
    thread_id text,
    title text,
    status public.session_status DEFAULT 'active'::public.session_status NOT NULL,
    context jsonb DEFAULT '{}'::jsonb,
    metadata jsonb DEFAULT '{}'::jsonb,
    message_count integer DEFAULT 0 NOT NULL,
    token_count integer DEFAULT 0 NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    completed_at timestamp with time zone,
    workspace_id uuid,
    pinned boolean DEFAULT false NOT NULL,
    group_channel_id uuid,
    flow_label jsonb,
    kind text DEFAULT 'chat'::text NOT NULL,
    room_visibility text,
    protection_level smallint,
    native_conversation jsonb,
    snoozed_until timestamp with time zone,
    settled_at timestamp with time zone,
    CONSTRAINT sessions_kind_chk CHECK ((kind = ANY (ARRAY['chat'::text, 'room'::text, 'automation'::text]))),
    CONSTRAINT sessions_protection_level_check CHECK (((protection_level >= 1) AND (protection_level <= 4))),
    CONSTRAINT sessions_room_visibility_chk CHECK ((((kind = 'room'::text) = (room_visibility IS NOT NULL)) AND ((room_visibility IS NULL) OR (room_visibility = ANY (ARRAY['space'::text, 'private'::text])))))
);

ALTER TABLE ONLY public.sessions FORCE ROW LEVEL SECURITY;


--
-- Name: settings; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.settings (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    key text NOT NULL,
    value text NOT NULL,
    value_type text DEFAULT 'string'::text NOT NULL,
    category text NOT NULL,
    description text,
    default_value text,
    is_secret boolean DEFAULT false NOT NULL,
    updated_by text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: skill_permissions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.skill_permissions (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    user_id uuid NOT NULL,
    skill_id text NOT NULL,
    action text NOT NULL,
    level public.permission_level NOT NULL,
    conditions jsonb DEFAULT '[]'::jsonb,
    granted_by uuid,
    reason text,
    expires_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);

ALTER TABLE ONLY public.skill_permissions FORCE ROW LEVEL SECURITY;


--
-- Name: skill_proposals; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.skill_proposals (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    fingerprint text NOT NULL,
    name text NOT NULL,
    description text NOT NULL,
    draft_prompt_template text NOT NULL,
    exemplar_count integer DEFAULT 1 NOT NULL,
    last_exemplar_at timestamp with time zone NOT NULL,
    status public.skill_proposal_status DEFAULT 'pending'::public.skill_proposal_status NOT NULL,
    rejected_until timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    kind public.skill_proposal_kind DEFAULT 'expert'::public.skill_proposal_kind NOT NULL,
    source_ref text,
    target_skill_id text,
    patch_old_text text,
    patch_new_text text,
    base_content_hash text,
    promoted_skill_id text,
    embedding public.vector,
    source_refs jsonb DEFAULT '[]'::jsonb NOT NULL,
    signal text,
    previous_draft text,
    merged_into_id uuid,
    surfaced_at timestamp with time zone,
    written_in uuid[] DEFAULT '{}'::uuid[] NOT NULL,
    written_level smallint,
    workspace_id uuid
);


--
-- Name: skill_registry_installs; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.skill_registry_installs (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    owner_key text NOT NULL,
    registry text NOT NULL,
    registry_url_sha256 text NOT NULL,
    name text NOT NULL,
    version text NOT NULL,
    content_hash text NOT NULL,
    skill_ids jsonb DEFAULT '[]'::jsonb NOT NULL,
    history jsonb DEFAULT '[]'::jsonb NOT NULL,
    installed_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: skill_selections; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.skill_selections (
    user_id text NOT NULL,
    scope text DEFAULT ''::text NOT NULL,
    skill_id text NOT NULL,
    mode text NOT NULL,
    workspace_id uuid,
    missing_since timestamp with time zone,
    CONSTRAINT skill_selections_check CHECK (
CASE
    WHEN (workspace_id IS NOT NULL) THEN ((scope = ('workspace:'::text || (workspace_id)::text)) AND (mode = 'always'::text))
    WHEN (scope = ''::text) THEN (mode = 'always'::text)
    ELSE ((scope !~~ 'workspace:%'::text) AND (mode = ANY (ARRAY['automatic'::text, 'session'::text])))
END)
);


--
-- Name: skill_topic_assignments; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.skill_topic_assignments (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    skill_id text NOT NULL,
    topic text NOT NULL,
    is_active boolean DEFAULT true NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: skills; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.skills (
    id text NOT NULL,
    name text NOT NULL,
    category text DEFAULT 'engineering'::text NOT NULL,
    description text NOT NULL,
    principles jsonb DEFAULT '[]'::jsonb NOT NULL,
    best_practices jsonb DEFAULT '[]'::jsonb NOT NULL,
    anti_patterns jsonb DEFAULT '[]'::jsonb NOT NULL,
    frameworks jsonb DEFAULT '[]'::jsonb NOT NULL,
    is_system boolean DEFAULT false NOT NULL,
    user_id uuid,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    content text DEFAULT ''::text,
    org_id uuid,
    triggers jsonb DEFAULT '[]'::jsonb NOT NULL,
    description_hash text,
    always_inject boolean DEFAULT false NOT NULL,
    description_embedding public.vector,
    last_used_at timestamp with time zone,
    usage_count integer DEFAULT 0 NOT NULL,
    archived_at timestamp with time zone,
    curation_notes text,
    owner_edited_at timestamp with time zone,
    example_prompt text,
    workspace_id uuid,
    CONSTRAINT skills_workspace_check CHECK (((workspace_id IS NULL) OR ((NOT is_system) AND (org_id IS NULL))))
);


--
-- Name: space_change_calls; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.space_change_calls (
    change_id uuid NOT NULL,
    workspace_id uuid NOT NULL,
    seq integer NOT NULL,
    tool text NOT NULL,
    tool_hash text NOT NULL,
    arguments text NOT NULL,
    check_tool text,
    check_hash text,
    check_arguments text,
    before_text text,
    before_hash text,
    state text DEFAULT 'pending'::text NOT NULL,
    result text,
    answer_level smallint,
    started_at timestamp with time zone,
    finished_at timestamp with time zone,
    CONSTRAINT space_change_calls_state_chk CHECK ((state = ANY (ARRAY['pending'::text, 'started'::text, 'done'::text, 'failed'::text, 'unclear'::text])))
);


--
-- Name: space_changes; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.space_changes (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    workspace_id uuid NOT NULL,
    number integer NOT NULL,
    connection_id uuid NOT NULL,
    connection_name text NOT NULL,
    endpoint_revision integer NOT NULL,
    protection_level smallint NOT NULL,
    requester_id uuid,
    session_id uuid NOT NULL,
    reason text NOT NULL,
    replaces integer,
    digest text NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    state text DEFAULT 'waiting'::text NOT NULL,
    state_reason text,
    decided_by uuid,
    decided_at timestamp with time zone,
    comment text,
    lease uuid,
    lease_until timestamp with time zone,
    finished_at timestamp with time zone,
    told_at timestamp with time zone,
    resolved_by uuid,
    resolved_at timestamp with time zone,
    happened boolean,
    resolution_note text,
    CONSTRAINT space_changes_state_chk CHECK ((state = ANY (ARRAY['waiting'::text, 'approved'::text, 'running'::text, 'done'::text, 'failed'::text, 'unclear'::text, 'stopped'::text, 'rejected'::text, 'returned'::text, 'withdrawn'::text, 'expired'::text])))
);


--
-- Name: space_connection_tools; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.space_connection_tools (
    connection_id uuid NOT NULL,
    workspace_id uuid NOT NULL,
    name text NOT NULL,
    hash text NOT NULL,
    definition jsonb NOT NULL,
    released_by uuid,
    released_at timestamp with time zone DEFAULT now() NOT NULL,
    mode text DEFAULT 'read'::text NOT NULL,
    check_tool text,
    check_arguments jsonb,
    CONSTRAINT space_connection_tools_check_chk CHECK ((((check_tool IS NULL) = (check_arguments IS NULL)) AND ((mode = 'propose'::text) OR (check_tool IS NULL)))),
    CONSTRAINT space_connection_tools_mode_chk CHECK ((mode = ANY (ARRAY['read'::text, 'propose'::text])))
);


--
-- Name: space_connections; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.space_connections (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    workspace_id uuid NOT NULL,
    name text NOT NULL,
    transport text NOT NULL,
    protection_level smallint NOT NULL,
    call_timeout_seconds integer DEFAULT 60 NOT NULL,
    revision integer DEFAULT 1 NOT NULL,
    set_up_by uuid,
    paused_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    endpoint_revision integer DEFAULT 1 NOT NULL,
    change_ttl_hours integer DEFAULT 168 NOT NULL,
    CONSTRAINT space_connections_change_ttl_chk CHECK (((change_ttl_hours >= 1) AND (change_ttl_hours <= 720))),
    CONSTRAINT space_connections_level_chk CHECK (((protection_level >= 1) AND (protection_level <= 4))),
    CONSTRAINT space_connections_timeout_chk CHECK (((call_timeout_seconds >= 5) AND (call_timeout_seconds <= 600))),
    CONSTRAINT space_connections_transport_chk CHECK ((transport = ANY (ARRAY['stdio'::text, 'http'::text])))
);


--
-- Name: space_member_notices; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.space_member_notices (
    workspace_id uuid NOT NULL,
    user_id uuid NOT NULL,
    period text NOT NULL,
    warned_at timestamp with time zone,
    paused_at timestamp with time zone,
    CONSTRAINT space_member_notices_period_check CHECK ((period = ANY (ARRAY['day'::text, 'month'::text])))
);


--
-- Name: space_memory; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.space_memory (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    workspace_id uuid NOT NULL,
    body text NOT NULL,
    author_kind text NOT NULL,
    author_user_id uuid,
    session_id uuid,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    retracted_at timestamp with time zone,
    retracted_by uuid,
    CONSTRAINT space_memory_author_kind_check CHECK ((author_kind = ANY (ARRAY['member'::text, 'agent'::text]))),
    CONSTRAINT space_memory_body_check CHECK ((char_length(body) <= 500))
);


--
-- Name: spend_budgets; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.spend_budgets (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid,
    scope_kind text NOT NULL,
    scope_ref text,
    period text NOT NULL,
    limit_usd numeric NOT NULL,
    warn_ratio real DEFAULT 0.8 NOT NULL,
    warned_at timestamp with time zone,
    paused_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT spend_budgets_limit_usd_check CHECK ((limit_usd > (0)::numeric)),
    CONSTRAINT spend_budgets_period_check CHECK ((period = ANY (ARRAY['day'::text, 'month'::text]))),
    CONSTRAINT spend_budgets_scope_kind_check CHECK ((scope_kind = ANY (ARRAY['user'::text, 'role'::text, 'workspace'::text, 'group_channel'::text, 'space'::text, 'space_member'::text]))),
    CONSTRAINT spend_budgets_user_id_chk CHECK (((user_id IS NOT NULL) OR (scope_kind = ANY (ARRAY['space'::text, 'space_member'::text]))))
);


--
-- Name: swarm_ledger_seq_seq; Type: SEQUENCE; Schema: public; Owner: -
--

CREATE SEQUENCE public.swarm_ledger_seq_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
-- Name: swarm_ledger_seq_seq; Type: SEQUENCE OWNED BY; Schema: public; Owner: -
--

ALTER SEQUENCE public.swarm_ledger_seq_seq OWNED BY public.run_events.seq;


--
-- Name: swarm_nodes; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.swarm_nodes (
    id text NOT NULL,
    root_session_id uuid NOT NULL,
    parent_node_id text,
    depth integer NOT NULL,
    kind public.swarm_node_kind NOT NULL,
    role text NOT NULL,
    expert_id uuid,
    topic_path text NOT NULL,
    subtopic text,
    model text NOT NULL,
    status public.swarm_node_status DEFAULT 'running'::public.swarm_node_status NOT NULL,
    token_cap integer NOT NULL,
    tokens_used integer DEFAULT 0 NOT NULL,
    wall_clock_cap_ms integer NOT NULL,
    fan_out_cap integer NOT NULL,
    fan_out_used integer DEFAULT 0 NOT NULL,
    brief_hash text NOT NULL,
    cache_hits integer DEFAULT 0 NOT NULL,
    result jsonb,
    error text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    completed_at timestamp with time zone,
    task_brief_preview text,
    spawn_mode text DEFAULT 'await'::text NOT NULL,
    collected_at timestamp with time zone,
    user_id text,
    workspace_id uuid,
    planned boolean DEFAULT false NOT NULL
);

ALTER TABLE ONLY public.swarm_nodes FORCE ROW LEVEL SECURITY;


--
-- Name: task_comments; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.task_comments (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    task_id uuid NOT NULL,
    user_id uuid NOT NULL,
    author_kind text NOT NULL,
    author_ref text NOT NULL,
    body text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: task_lists; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.task_lists (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    name text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: task_note_links; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.task_note_links (
    task_id uuid NOT NULL,
    note_id uuid NOT NULL,
    anchor text,
    created_by uuid,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    pending_checked boolean
);


--
-- Name: task_state; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.task_state (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    session_id uuid NOT NULL,
    swarm_node_id text,
    user_id uuid NOT NULL,
    workspace_id uuid,
    owner_agent text NOT NULL,
    task_kind text NOT NULL,
    status text NOT NULL,
    inputs jsonb DEFAULT '{}'::jsonb NOT NULL,
    outputs jsonb DEFAULT '{}'::jsonb NOT NULL,
    depends_on uuid[] DEFAULT '{}'::uuid[] NOT NULL,
    error text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: task_user_state; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.task_user_state (
    task_id uuid NOT NULL,
    user_id uuid NOT NULL,
    important boolean DEFAULT false NOT NULL,
    my_day_on date,
    sort_order double precision,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: tasks; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.tasks (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    title text NOT NULL,
    notes text,
    status text DEFAULT 'open'::text NOT NULL,
    priority integer DEFAULT 0 NOT NULL,
    due_at timestamp with time zone,
    completed_at timestamp with time zone,
    source text DEFAULT 'user'::text NOT NULL,
    source_ref jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    category text,
    parent_id uuid,
    blocked_by uuid[] DEFAULT '{}'::uuid[] NOT NULL,
    estimate text,
    assignee_kind text,
    assignee_ref text,
    checked_out_by text,
    checked_out_at timestamp with time zone,
    checkout_run_id text,
    remind_at timestamp with time zone,
    reminded_at timestamp with time zone,
    sort_order double precision DEFAULT (- (EXTRACT(epoch FROM now()) * (1000)::numeric)) NOT NULL,
    repeat jsonb,
    repeat_next_id uuid
);


--
-- Name: tool_actions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.tool_actions (
    id uuid NOT NULL,
    user_id text NOT NULL,
    session_id text NOT NULL,
    agent_id text NOT NULL,
    pipeline_id text,
    node_key text,
    tool_id text NOT NULL,
    tool_name text NOT NULL,
    argument_hash text NOT NULL,
    status text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    finished_at timestamp with time zone,
    reviewed_at timestamp with time zone,
    review_id text,
    attempt_id text,
    CONSTRAINT tool_actions_status_check CHECK ((status = ANY (ARRAY['started'::text, 'completed'::text, 'uncertain'::text, 'not_executed'::text])))
);


--
-- Name: topics_config; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.topics_config (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    topic text NOT NULL,
    executor_model text,
    temperature real,
    max_tokens integer,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: trajectory_runs; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.trajectory_runs (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    root_session_id uuid NOT NULL,
    outcome public.trajectory_outcome NOT NULL,
    started_at timestamp with time zone NOT NULL,
    ended_at timestamp with time zone NOT NULL,
    total_tokens integer DEFAULT 0 NOT NULL,
    jsonl_path text NOT NULL,
    jsonl_line integer NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    workspace_id uuid
);

ALTER TABLE ONLY public.trajectory_runs FORCE ROW LEVEL SECURITY;


--
-- Name: user_model_bindings; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.user_model_bindings (
    user_id uuid NOT NULL,
    topic text NOT NULL,
    model_name text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: user_quotas; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.user_quotas (
    user_id uuid NOT NULL,
    max_concurrent_agents integer,
    max_tokens_per_day integer,
    max_api_calls_per_minute integer,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);

ALTER TABLE ONLY public.user_quotas FORCE ROW LEVEL SECURITY;


--
-- Name: users; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.users (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    username text NOT NULL,
    email text,
    password_hash text,
    is_admin boolean DEFAULT false NOT NULL,
    is_active boolean DEFAULT true NOT NULL,
    totp_secret text,
    totp_enabled boolean DEFAULT false NOT NULL,
    passkey_credentials jsonb DEFAULT '[]'::jsonb,
    channel_bindings jsonb DEFAULT '[]'::jsonb,
    preferences jsonb DEFAULT '{}'::jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    last_login_at timestamp with time zone,
    org_id uuid,
    deactivated_by text,
    kind text DEFAULT 'local'::text NOT NULL,
    remote_instance_id text,
    remote_user_ref text,
    install_models boolean DEFAULT true NOT NULL,
    CONSTRAINT users_deactivated_by_check CHECK (((deactivated_by IS NULL) OR (deactivated_by = 'admin'::text) OR (deactivated_by ~~ 'scim:%'::text))),
    CONSTRAINT users_kind_chk CHECK ((((kind = 'local'::text) AND ("left"(username, 1) <> '~'::text) AND (remote_instance_id IS NULL) AND (remote_user_ref IS NULL)) OR ((kind = 'remote'::text) AND ("left"(username, 1) = '~'::text) AND (email IS NULL) AND (password_hash IS NULL) AND (is_admin = false) AND (totp_enabled = false) AND (remote_instance_id IS NOT NULL) AND (remote_user_ref IS NOT NULL))))
);


--
-- Name: vault; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.vault (
    id uuid DEFAULT public.uuid_generate_v4() NOT NULL,
    user_id text NOT NULL,
    name text NOT NULL,
    credential_type public.credential_type NOT NULL,
    encrypted_value text NOT NULL,
    encryption_iv text NOT NULL,
    encryption_auth_tag text NOT NULL,
    description text,
    tags text[] DEFAULT '{}'::text[],
    metadata jsonb DEFAULT '{}'::jsonb,
    allowed_skills text[] DEFAULT '{}'::text[],
    allowed_agents text[] DEFAULT '{}'::text[],
    is_active boolean DEFAULT true NOT NULL,
    expires_at timestamp with time zone,
    last_accessed_at timestamp with time zone,
    access_count text DEFAULT '0'::text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    scope public.vault_scope DEFAULT 'user'::public.vault_scope NOT NULL,
    key_version integer DEFAULT 1 NOT NULL,
    workspace_id uuid,
    CONSTRAINT vault_space_workspace_chk CHECK ((((scope)::text <> 'space'::text) OR (workspace_id IS NOT NULL)))
);

ALTER TABLE ONLY public.vault FORCE ROW LEVEL SECURITY;


--
-- Name: verification_evidence; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.verification_evidence (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    session_id uuid NOT NULL,
    pipeline_id uuid,
    stage text,
    node_id text,
    kind public.verification_kind NOT NULL,
    passed boolean NOT NULL,
    confidence text,
    detail jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: workspace_deletions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.workspace_deletions (
    workspace_id uuid NOT NULL,
    user_id uuid NOT NULL,
    name text NOT NULL,
    files_dir text NOT NULL,
    state text DEFAULT 'stopping'::text NOT NULL,
    digest text NOT NULL,
    counts jsonb DEFAULT '[]'::jsonb NOT NULL,
    work jsonb DEFAULT '{}'::jsonb NOT NULL,
    attempts integer DEFAULT 0 NOT NULL,
    last_error text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    files_at timestamp with time zone,
    tried_at timestamp with time zone,
    finished_at timestamp with time zone,
    CONSTRAINT workspace_deletions_state_chk CHECK ((state = ANY (ARRAY['stopping'::text, 'purging'::text, 'files'::text, 'done'::text])))
);


--
-- Name: workspace_invites; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.workspace_invites (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    workspace_id uuid NOT NULL,
    role text NOT NULL,
    scope jsonb,
    token_hash text NOT NULL,
    created_by uuid NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    max_uses integer DEFAULT 1 NOT NULL,
    use_count integer DEFAULT 0 NOT NULL,
    revoked_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT workspace_invites_max_uses_check CHECK (((max_uses >= 1) AND (max_uses <= 100))),
    CONSTRAINT workspace_invites_role_check CHECK ((role = ANY (ARRAY['editor'::text, 'commenter'::text, 'viewer'::text, 'guest'::text]))),
    CONSTRAINT workspace_invites_scope_chk CHECK (((role = 'guest'::text) OR (scope IS NULL)))
);


--
-- Name: workspace_members; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.workspace_members (
    workspace_id uuid NOT NULL,
    user_id uuid NOT NULL,
    role text NOT NULL,
    scope jsonb,
    invited_by uuid,
    joined_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT workspace_members_remote_owner_chk CHECK (((role <> 'owner'::text) OR (NOT public.workspace_member_is_remote(user_id)))),
    CONSTRAINT workspace_members_role_check CHECK ((role = ANY (ARRAY['owner'::text, 'editor'::text, 'commenter'::text, 'viewer'::text, 'guest'::text]))),
    CONSTRAINT workspace_members_scope_chk CHECK (((role = 'guest'::text) = (scope IS NOT NULL)))
);


--
-- Name: workspace_models; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.workspace_models (
    workspace_id uuid NOT NULL,
    scope text NOT NULL,
    name text NOT NULL,
    slot text NOT NULL,
    model_name text NOT NULL,
    CONSTRAINT workspace_models_role_chk CHECK (((scope = 'topic'::text) OR (slot = 'primary'::text))),
    CONSTRAINT workspace_models_scope_chk CHECK ((scope = ANY (ARRAY['topic'::text, 'role'::text]))),
    CONSTRAINT workspace_models_slot_chk CHECK ((slot = ANY (ARRAY['primary'::text, 'backup'::text, 'executor'::text])))
);


--
-- Name: workspace_project_repos; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.workspace_project_repos (
    workspace_id uuid NOT NULL,
    root_path text NOT NULL,
    base_branch text,
    is_default boolean DEFAULT false NOT NULL,
    "position" integer DEFAULT 0 NOT NULL
);


--
-- Name: workspace_projects; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.workspace_projects (
    workspace_id uuid NOT NULL,
    instructions text DEFAULT ''::text NOT NULL,
    revision integer DEFAULT 1 NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT workspace_projects_instructions_chk CHECK ((char_length(instructions) <= 16000))
);


--
-- Name: workspace_repos; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.workspace_repos (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    workspace_id uuid,
    name text NOT NULL,
    root_path text NOT NULL,
    remote_url text,
    default_branch text,
    kind text DEFAULT 'unknown'::text NOT NULL,
    languages text[] DEFAULT '{}'::text[] NOT NULL,
    package_name text,
    dependencies jsonb DEFAULT '[]'::jsonb NOT NULL,
    repo_map text,
    has_agents_md boolean DEFAULT false NOT NULL,
    last_scanned_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    symbol_index jsonb
);


--
-- Name: workspace_settle_actions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.workspace_settle_actions (
    workspace_id uuid NOT NULL,
    clean_worktrees boolean DEFAULT false NOT NULL,
    stop_processes boolean DEFAULT false NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: workspaces; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.workspaces (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid,
    slug text NOT NULL,
    name text NOT NULL,
    is_default boolean DEFAULT false NOT NULL,
    metadata jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    files_dir text NOT NULL,
    kind text DEFAULT 'personal'::text NOT NULL,
    created_by uuid,
    archived_at timestamp with time zone,
    agent_edit_mode text DEFAULT 'suggest'::text NOT NULL,
    agent_funding text DEFAULT 'unattended'::text NOT NULL,
    sponsor_user_id uuid,
    sponsor_models jsonb DEFAULT '[]'::jsonb NOT NULL,
    CONSTRAINT workspaces_agent_edit_mode_chk CHECK ((agent_edit_mode = ANY (ARRAY['suggest'::text, 'direct'::text]))),
    CONSTRAINT workspaces_agent_funding_chk CHECK ((agent_funding = ANY (ARRAY['own'::text, 'unattended'::text, 'sponsored'::text]))),
    CONSTRAINT workspaces_kind_chk CHECK ((((kind = 'personal'::text) AND (user_id IS NOT NULL)) OR ((kind = 'deleting'::text) AND (user_id IS NOT NULL) AND (is_default = false)) OR ((kind = 'shared'::text) AND (user_id IS NULL) AND (is_default = false))))
);

ALTER TABLE ONLY public.workspaces FORCE ROW LEVEL SECURITY;


--
-- Name: __drizzle_migrations id; Type: DEFAULT; Schema: drizzle; Owner: -
--

ALTER TABLE ONLY drizzle.__drizzle_migrations ALTER COLUMN id SET DEFAULT nextval('drizzle.__drizzle_migrations_id_seq'::regclass);


--
-- Name: agent_events id; Type: DEFAULT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.agent_events ALTER COLUMN id SET DEFAULT nextval('public.agent_events_id_seq'::regclass);


--
-- Name: background_jobs seq; Type: DEFAULT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.background_jobs ALTER COLUMN seq SET DEFAULT nextval('public.background_jobs_seq_seq'::regclass);


--
-- Name: companion_events seq; Type: DEFAULT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_events ALTER COLUMN seq SET DEFAULT nextval('public.companion_events_seq_seq'::regclass);


--
-- Name: kv_queue seq; Type: DEFAULT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.kv_queue ALTER COLUMN seq SET DEFAULT nextval('public.kv_queue_seq_seq'::regclass);


--
-- Name: pipeline_checkpoints seq; Type: DEFAULT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.pipeline_checkpoints ALTER COLUMN seq SET DEFAULT nextval('public.pipeline_checkpoints_seq_seq'::regclass);


--
-- Name: run_events seq; Type: DEFAULT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.run_events ALTER COLUMN seq SET DEFAULT nextval('public.swarm_ledger_seq_seq'::regclass);


--
-- Name: __drizzle_migrations __drizzle_migrations_pkey; Type: CONSTRAINT; Schema: drizzle; Owner: -
--

ALTER TABLE ONLY drizzle.__drizzle_migrations
    ADD CONSTRAINT __drizzle_migrations_pkey PRIMARY KEY (id);


--
-- Name: agent_approvals agent_approvals_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.agent_approvals
    ADD CONSTRAINT agent_approvals_pkey PRIMARY KEY (id);


--
-- Name: agent_events agent_events_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.agent_events
    ADD CONSTRAINT agent_events_pkey PRIMARY KEY (id);


--
-- Name: agents agents_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.agents
    ADD CONSTRAINT agents_pkey PRIMARY KEY (id);


--
-- Name: api_tokens api_tokens_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.api_tokens
    ADD CONSTRAINT api_tokens_pkey PRIMARY KEY (id);


--
-- Name: api_tokens api_tokens_token_hash_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.api_tokens
    ADD CONSTRAINT api_tokens_token_hash_key UNIQUE (token_hash);


--
-- Name: artifact_agent_refresh artifact_agent_refresh_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_agent_refresh
    ADD CONSTRAINT artifact_agent_refresh_pkey PRIMARY KEY (artifact_id);


--
-- Name: artifact_data_snapshots artifact_data_snapshots_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_data_snapshots
    ADD CONSTRAINT artifact_data_snapshots_pkey PRIMARY KEY (id);


--
-- Name: artifact_data_sources artifact_data_sources_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_data_sources
    ADD CONSTRAINT artifact_data_sources_pkey PRIMARY KEY (id);


--
-- Name: artifact_exports artifact_exports_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_exports
    ADD CONSTRAINT artifact_exports_pkey PRIMARY KEY (id);


--
-- Name: artifact_share_links artifact_share_links_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_share_links
    ADD CONSTRAINT artifact_share_links_pkey PRIMARY KEY (id);


--
-- Name: artifact_transforms artifact_transforms_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_transforms
    ADD CONSTRAINT artifact_transforms_pkey PRIMARY KEY (id);


--
-- Name: artifact_versions artifact_versions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_versions
    ADD CONSTRAINT artifact_versions_pkey PRIMARY KEY (id);


--
-- Name: artifact_widgets artifact_widgets_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_widgets
    ADD CONSTRAINT artifact_widgets_pkey PRIMARY KEY (id);


--
-- Name: artifacts artifacts_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifacts
    ADD CONSTRAINT artifacts_pkey PRIMARY KEY (id);


--
-- Name: audit_log audit_log_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_log
    ADD CONSTRAINT audit_log_pkey PRIMARY KEY (id);


--
-- Name: background_jobs background_jobs_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.background_jobs
    ADD CONSTRAINT background_jobs_pkey PRIMARY KEY (id);


--
-- Name: calendar_feeds calendar_feeds_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.calendar_feeds
    ADD CONSTRAINT calendar_feeds_pkey PRIMARY KEY (user_id);


--
-- Name: calendar_feeds calendar_feeds_token_hash_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.calendar_feeds
    ADD CONSTRAINT calendar_feeds_token_hash_key UNIQUE (token_hash);


--
-- Name: capabilities capabilities_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.capabilities
    ADD CONSTRAINT capabilities_pkey PRIMARY KEY (id);


--
-- Name: capabilities capabilities_tool_id_unique; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.capabilities
    ADD CONSTRAINT capabilities_tool_id_unique UNIQUE (tool_id);


--
-- Name: case_links case_links_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.case_links
    ADD CONSTRAINT case_links_pkey PRIMARY KEY (id);


--
-- Name: cases cases_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.cases
    ADD CONSTRAINT cases_pkey PRIMARY KEY (id);


--
-- Name: channel_deliveries channel_deliveries_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.channel_deliveries
    ADD CONSTRAINT channel_deliveries_pkey PRIMARY KEY (id);


--
-- Name: channel_identities channel_identities_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.channel_identities
    ADD CONSTRAINT channel_identities_pkey PRIMARY KEY (id);


--
-- Name: channel_link_codes channel_link_codes_code_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.channel_link_codes
    ADD CONSTRAINT channel_link_codes_code_key UNIQUE (code);


--
-- Name: channel_link_codes channel_link_codes_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.channel_link_codes
    ADD CONSTRAINT channel_link_codes_pkey PRIMARY KEY (id);


--
-- Name: cleanup_audit_log cleanup_audit_log_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.cleanup_audit_log
    ADD CONSTRAINT cleanup_audit_log_pkey PRIMARY KEY (id);


--
-- Name: compaction_entries compaction_entries_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.compaction_entries
    ADD CONSTRAINT compaction_entries_pkey PRIMARY KEY (id);


--
-- Name: companion_actions companion_actions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_actions
    ADD CONSTRAINT companion_actions_pkey PRIMARY KEY (id);


--
-- Name: companion_activations companion_activations_goal_id_request_key_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_activations
    ADD CONSTRAINT companion_activations_goal_id_request_key_key UNIQUE (goal_id, request_key);


--
-- Name: companion_activations companion_activations_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_activations
    ADD CONSTRAINT companion_activations_pkey PRIMARY KEY (id);


--
-- Name: companion_admission_mutex companion_admission_mutex_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_admission_mutex
    ADD CONSTRAINT companion_admission_mutex_pkey PRIMARY KEY (id);


--
-- Name: companion_claim_mutex companion_claim_mutex_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_claim_mutex
    ADD CONSTRAINT companion_claim_mutex_pkey PRIMARY KEY (id);


--
-- Name: companion_claims companion_claims_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_claims
    ADD CONSTRAINT companion_claims_pkey PRIMARY KEY (resource);


--
-- Name: companion_events companion_events_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_events
    ADD CONSTRAINT companion_events_pkey PRIMARY KEY (seq);


--
-- Name: companion_goals companion_goals_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_goals
    ADD CONSTRAINT companion_goals_pkey PRIMARY KEY (id);


--
-- Name: companion_incidents companion_incidents_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_incidents
    ADD CONSTRAINT companion_incidents_pkey PRIMARY KEY (id);


--
-- Name: companion_instructions companion_instructions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_instructions
    ADD CONSTRAINT companion_instructions_pkey PRIMARY KEY (id);


--
-- Name: companion_lookaround companion_lookaround_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_lookaround
    ADD CONSTRAINT companion_lookaround_pkey PRIMARY KEY (user_id, workspace_id);


--
-- Name: companion_reports companion_reports_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_reports
    ADD CONSTRAINT companion_reports_pkey PRIMARY KEY (id);


--
-- Name: companion_session_links companion_session_links_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_session_links
    ADD CONSTRAINT companion_session_links_pkey PRIMARY KEY (id);


--
-- Name: companion_settings companion_settings_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_settings
    ADD CONSTRAINT companion_settings_pkey PRIMARY KEY (id);


--
-- Name: companion_stage_reservations companion_stage_reservations_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_stage_reservations
    ADD CONSTRAINT companion_stage_reservations_pkey PRIMARY KEY (pipeline_id);


--
-- Name: companion_suggestions companion_suggestions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_suggestions
    ADD CONSTRAINT companion_suggestions_pkey PRIMARY KEY (id);


--
-- Name: companion_wakes companion_wakes_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_wakes
    ADD CONSTRAINT companion_wakes_pkey PRIMARY KEY (id);


--
-- Name: conformance_runs conformance_runs_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.conformance_runs
    ADD CONSTRAINT conformance_runs_pkey PRIMARY KEY (id);


--
-- Name: contacts contacts_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.contacts
    ADD CONSTRAINT contacts_pkey PRIMARY KEY (id);


--
-- Name: context_hooks context_hooks_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.context_hooks
    ADD CONSTRAINT context_hooks_pkey PRIMARY KEY (id);


--
-- Name: context_turns context_turns_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.context_turns
    ADD CONSTRAINT context_turns_pkey PRIMARY KEY (id);


--
-- Name: cost_log cost_log_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.cost_log
    ADD CONSTRAINT cost_log_pkey PRIMARY KEY (id);


--
-- Name: deleted_session_levels deleted_session_levels_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.deleted_session_levels
    ADD CONSTRAINT deleted_session_levels_pkey PRIMARY KEY (session_id);


--
-- Name: docker_project_owners docker_project_owners_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.docker_project_owners
    ADD CONSTRAINT docker_project_owners_pkey PRIMARY KEY (identity);


--
-- Name: documents documents_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.documents
    ADD CONSTRAINT documents_pkey PRIMARY KEY (id);


--
-- Name: email_channel_messages email_channel_messages_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.email_channel_messages
    ADD CONSTRAINT email_channel_messages_pkey PRIMARY KEY (id);


--
-- Name: email_handled email_handled_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.email_handled
    ADD CONSTRAINT email_handled_pkey PRIMARY KEY (id);


--
-- Name: email_index email_index_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.email_index
    ADD CONSTRAINT email_index_pkey PRIMARY KEY (id);


--
-- Name: email_index_state email_index_state_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.email_index_state
    ADD CONSTRAINT email_index_state_pkey PRIMARY KEY (id);


--
-- Name: email_snoozes email_snoozes_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.email_snoozes
    ADD CONSTRAINT email_snoozes_pkey PRIMARY KEY (id);


--
-- Name: email_triage_labels email_triage_labels_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.email_triage_labels
    ADD CONSTRAINT email_triage_labels_pkey PRIMARY KEY (id);


--
-- Name: embeddings embeddings_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.embeddings
    ADD CONSTRAINT embeddings_pkey PRIMARY KEY (id);


--
-- Name: eval_runs eval_runs_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.eval_runs
    ADD CONSTRAINT eval_runs_pkey PRIMARY KEY (id);


--
-- Name: federation_instances federation_instances_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.federation_instances
    ADD CONSTRAINT federation_instances_pkey PRIMARY KEY (instance_id);


--
-- Name: file_leases file_leases_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.file_leases
    ADD CONSTRAINT file_leases_pkey PRIMARY KEY (workspace_id, path);


--
-- Name: form_links form_links_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.form_links
    ADD CONSTRAINT form_links_pkey PRIMARY KEY (id);


--
-- Name: group_channel_feedback group_channel_feedback_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.group_channel_feedback
    ADD CONSTRAINT group_channel_feedback_pkey PRIMARY KEY (id);


--
-- Name: group_channel_rooms group_channel_rooms_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.group_channel_rooms
    ADD CONSTRAINT group_channel_rooms_pkey PRIMARY KEY (group_channel_id, thread_id);


--
-- Name: group_channels group_channels_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.group_channels
    ADD CONSTRAINT group_channels_pkey PRIMARY KEY (id);


--
-- Name: heartbeat_checks heartbeat_checks_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.heartbeat_checks
    ADD CONSTRAINT heartbeat_checks_pkey PRIMARY KEY (id);


--
-- Name: hidden_skills hidden_skills_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.hidden_skills
    ADD CONSTRAINT hidden_skills_pkey PRIMARY KEY (user_id, skill_id);


--
-- Name: hook_executions hook_executions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.hook_executions
    ADD CONSTRAINT hook_executions_pkey PRIMARY KEY (id);


--
-- Name: hook_thread_sessions hook_thread_sessions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.hook_thread_sessions
    ADD CONSTRAINT hook_thread_sessions_pkey PRIMARY KEY (hook_id, thread_key);


--
-- Name: hooks hooks_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.hooks
    ADD CONSTRAINT hooks_pkey PRIMARY KEY (id);


--
-- Name: impersonation_sessions impersonation_sessions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.impersonation_sessions
    ADD CONSTRAINT impersonation_sessions_pkey PRIMARY KEY (id);


--
-- Name: index_backlog index_backlog_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.index_backlog
    ADD CONSTRAINT index_backlog_pkey PRIMARY KEY (kind, source_id);


--
-- Name: inline_ui_blocks inline_ui_blocks_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inline_ui_blocks
    ADD CONSTRAINT inline_ui_blocks_pkey PRIMARY KEY (id);


--
-- Name: knowledge_links knowledge_links_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.knowledge_links
    ADD CONSTRAINT knowledge_links_pkey PRIMARY KEY (id);


--
-- Name: kv_queue kv_queue_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.kv_queue
    ADD CONSTRAINT kv_queue_pkey PRIMARY KEY (id);


--
-- Name: kv_store kv_store_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.kv_store
    ADD CONSTRAINT kv_store_pkey PRIMARY KEY (key);


--
-- Name: mail_accounts mail_accounts_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.mail_accounts
    ADD CONSTRAINT mail_accounts_pkey PRIMARY KEY (id);


--
-- Name: mail_messages mail_messages_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.mail_messages
    ADD CONSTRAINT mail_messages_pkey PRIMARY KEY (id);


--
-- Name: mail_raw mail_raw_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.mail_raw
    ADD CONSTRAINT mail_raw_pkey PRIMARY KEY (message_id);


--
-- Name: memories memories_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.memories
    ADD CONSTRAINT memories_pkey PRIMARY KEY (id);


--
-- Name: messages messages_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.messages
    ADD CONSTRAINT messages_pkey PRIMARY KEY (id);


--
-- Name: model_config model_config_name_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_config
    ADD CONSTRAINT model_config_name_key UNIQUE (name);


--
-- Name: model_config model_config_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_config
    ADD CONSTRAINT model_config_pkey PRIMARY KEY (id);


--
-- Name: monitors monitors_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.monitors
    ADD CONSTRAINT monitors_pkey PRIMARY KEY (id);


--
-- Name: note_edit_proposals note_edit_proposals_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.note_edit_proposals
    ADD CONSTRAINT note_edit_proposals_pkey PRIMARY KEY (id);


--
-- Name: note_revisions note_revisions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.note_revisions
    ADD CONSTRAINT note_revisions_pkey PRIMARY KEY (id);


--
-- Name: notes notes_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.notes
    ADD CONSTRAINT notes_pkey PRIMARY KEY (id);


--
-- Name: notification_destinations notification_destinations_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.notification_destinations
    ADD CONSTRAINT notification_destinations_pkey PRIMARY KEY (id);


--
-- Name: notifications notifications_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.notifications
    ADD CONSTRAINT notifications_pkey PRIMARY KEY (id);


--
-- Name: org_members org_members_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.org_members
    ADD CONSTRAINT org_members_pkey PRIMARY KEY (org_id, user_id);


--
-- Name: org_sso_config org_sso_config_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.org_sso_config
    ADD CONSTRAINT org_sso_config_pkey PRIMARY KEY (org_id);


--
-- Name: organizations organizations_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.organizations
    ADD CONSTRAINT organizations_pkey PRIMARY KEY (id);


--
-- Name: organizations organizations_slug_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.organizations
    ADD CONSTRAINT organizations_slug_key UNIQUE (slug);


--
-- Name: permission_requests permission_requests_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.permission_requests
    ADD CONSTRAINT permission_requests_pkey PRIMARY KEY (id);


--
-- Name: pipeline_checkpoints pipeline_checkpoints_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.pipeline_checkpoints
    ADD CONSTRAINT pipeline_checkpoints_pkey PRIMARY KEY (seq);


--
-- Name: pipeline_edges pipeline_edges_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.pipeline_edges
    ADD CONSTRAINT pipeline_edges_pkey PRIMARY KEY (id);


--
-- Name: pipeline_nodes pipeline_stages_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.pipeline_nodes
    ADD CONSTRAINT pipeline_stages_pkey PRIMARY KEY (id);


--
-- Name: pipeline_templates pipeline_templates_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.pipeline_templates
    ADD CONSTRAINT pipeline_templates_pkey PRIMARY KEY (id);


--
-- Name: pipelines pipelines_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.pipelines
    ADD CONSTRAINT pipelines_pkey PRIMARY KEY (id);


--
-- Name: plan_items plan_items_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plan_items
    ADD CONSTRAINT plan_items_pkey PRIMARY KEY (id);


--
-- Name: plugin_items plugin_items_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_items
    ADD CONSTRAINT plugin_items_pkey PRIMARY KEY (package_name, kind, provider, item_id);


--
-- Name: plugin_listing_pins plugin_listing_pins_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_listing_pins
    ADD CONSTRAINT plugin_listing_pins_pkey PRIMARY KEY (registry_url, name, version);


--
-- Name: plugin_marketplace_keys plugin_marketplace_keys_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_marketplace_keys
    ADD CONSTRAINT plugin_marketplace_keys_pkey PRIMARY KEY (registry_url);


--
-- Name: plugin_packages plugin_packages_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_packages
    ADD CONSTRAINT plugin_packages_pkey PRIMARY KEY (name);


--
-- Name: plugin_registry_state plugin_registry_state_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_registry_state
    ADD CONSTRAINT plugin_registry_state_pkey PRIMARY KEY (registry_url);


--
-- Name: plugin_revocations plugin_revocations_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_revocations
    ADD CONSTRAINT plugin_revocations_pkey PRIMARY KEY (id);


--
-- Name: plugin_update_notices plugin_update_notices_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_update_notices
    ADD CONSTRAINT plugin_update_notices_pkey PRIMARY KEY (name, version);


--
-- Name: profiles profiles_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.profiles
    ADD CONSTRAINT profiles_pkey PRIMARY KEY (id);


--
-- Name: push_tokens push_tokens_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.push_tokens
    ADD CONSTRAINT push_tokens_pkey PRIMARY KEY (id);


--
-- Name: push_tokens push_tokens_token_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.push_tokens
    ADD CONSTRAINT push_tokens_token_key UNIQUE (token);


--
-- Name: record_types record_types_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.record_types
    ADD CONSTRAINT record_types_pkey PRIMARY KEY (id);


--
-- Name: records records_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.records
    ADD CONSTRAINT records_pkey PRIMARY KEY (id);


--
-- Name: recurring_tasks recurring_tasks_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.recurring_tasks
    ADD CONSTRAINT recurring_tasks_pkey PRIMARY KEY (id);


--
-- Name: remote_spaces remote_spaces_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.remote_spaces
    ADD CONSTRAINT remote_spaces_pkey PRIMARY KEY (id);


--
-- Name: retention_policies retention_policies_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.retention_policies
    ADD CONSTRAINT retention_policies_pkey PRIMARY KEY (purpose);


--
-- Name: roles roles_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.roles
    ADD CONSTRAINT roles_pkey PRIMARY KEY (id);


--
-- Name: roles roles_role_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.roles
    ADD CONSTRAINT roles_role_key UNIQUE (role);


--
-- Name: room_feedback room_feedback_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.room_feedback
    ADD CONSTRAINT room_feedback_pkey PRIMARY KEY (message_id, user_id);


--
-- Name: room_members room_members_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.room_members
    ADD CONSTRAINT room_members_pkey PRIMARY KEY (session_id, user_id);


--
-- Name: room_modes room_modes_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.room_modes
    ADD CONSTRAINT room_modes_pkey PRIMARY KEY (session_id);


--
-- Name: room_reads room_reads_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.room_reads
    ADD CONSTRAINT room_reads_pkey PRIMARY KEY (session_id, user_id);


--
-- Name: scan_folder_files scan_folder_files_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.scan_folder_files
    ADD CONSTRAINT scan_folder_files_pkey PRIMARY KEY (id);


--
-- Name: scan_folders scan_folders_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.scan_folders
    ADD CONSTRAINT scan_folders_pkey PRIMARY KEY (id);


--
-- Name: self_changes self_changes_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.self_changes
    ADD CONSTRAINT self_changes_pkey PRIMARY KEY (id);


--
-- Name: session_file_products session_file_products_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_file_products
    ADD CONSTRAINT session_file_products_pkey PRIMARY KEY (session_id, path);


--
-- Name: session_followups session_followups_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_followups
    ADD CONSTRAINT session_followups_pkey PRIMARY KEY (id);


--
-- Name: session_guest_links session_guest_links_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_guest_links
    ADD CONSTRAINT session_guest_links_pkey PRIMARY KEY (id);


--
-- Name: session_guest_links session_guest_links_token_hash_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_guest_links
    ADD CONSTRAINT session_guest_links_token_hash_key UNIQUE (token_hash);


--
-- Name: session_guest_messages session_guest_messages_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_guest_messages
    ADD CONSTRAINT session_guest_messages_pkey PRIMARY KEY (id);


--
-- Name: session_instructions session_instructions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_instructions
    ADD CONSTRAINT session_instructions_pkey PRIMARY KEY (session_id);


--
-- Name: session_pull_requests session_pull_requests_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_pull_requests
    ADD CONSTRAINT session_pull_requests_pkey PRIMARY KEY (id);


--
-- Name: session_settle_log session_settle_log_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_settle_log
    ADD CONSTRAINT session_settle_log_pkey PRIMARY KEY (id);


--
-- Name: sessions sessions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.sessions
    ADD CONSTRAINT sessions_pkey PRIMARY KEY (id);


--
-- Name: settings settings_key_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.settings
    ADD CONSTRAINT settings_key_key UNIQUE (key);


--
-- Name: settings settings_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.settings
    ADD CONSTRAINT settings_pkey PRIMARY KEY (id);


--
-- Name: skill_permissions skill_permissions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skill_permissions
    ADD CONSTRAINT skill_permissions_pkey PRIMARY KEY (id);


--
-- Name: skill_proposals skill_proposals_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skill_proposals
    ADD CONSTRAINT skill_proposals_pkey PRIMARY KEY (id);


--
-- Name: skill_registry_installs skill_registry_installs_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skill_registry_installs
    ADD CONSTRAINT skill_registry_installs_pkey PRIMARY KEY (id);


--
-- Name: skill_selections skill_selections_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skill_selections
    ADD CONSTRAINT skill_selections_pkey PRIMARY KEY (user_id, scope, skill_id);


--
-- Name: skill_topic_assignments skill_topic_assignments_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skill_topic_assignments
    ADD CONSTRAINT skill_topic_assignments_pkey PRIMARY KEY (id);


--
-- Name: skills skills_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skills
    ADD CONSTRAINT skills_pkey PRIMARY KEY (id);


--
-- Name: space_change_calls space_change_calls_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_change_calls
    ADD CONSTRAINT space_change_calls_pkey PRIMARY KEY (change_id, seq);


--
-- Name: space_changes space_changes_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_changes
    ADD CONSTRAINT space_changes_pkey PRIMARY KEY (id);


--
-- Name: space_connection_tools space_connection_tools_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_connection_tools
    ADD CONSTRAINT space_connection_tools_pkey PRIMARY KEY (connection_id, name);


--
-- Name: space_connections space_connections_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_connections
    ADD CONSTRAINT space_connections_pkey PRIMARY KEY (id);


--
-- Name: space_member_notices space_member_notices_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_member_notices
    ADD CONSTRAINT space_member_notices_pkey PRIMARY KEY (workspace_id, user_id, period);


--
-- Name: space_memory space_memory_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_memory
    ADD CONSTRAINT space_memory_pkey PRIMARY KEY (id);


--
-- Name: spend_budgets spend_budgets_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.spend_budgets
    ADD CONSTRAINT spend_budgets_pkey PRIMARY KEY (id);


--
-- Name: run_events swarm_ledger_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.run_events
    ADD CONSTRAINT swarm_ledger_pkey PRIMARY KEY (seq);


--
-- Name: swarm_nodes swarm_nodes_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.swarm_nodes
    ADD CONSTRAINT swarm_nodes_pkey PRIMARY KEY (id);


--
-- Name: task_comments task_comments_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_comments
    ADD CONSTRAINT task_comments_pkey PRIMARY KEY (id);


--
-- Name: task_lists task_lists_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_lists
    ADD CONSTRAINT task_lists_pkey PRIMARY KEY (id);


--
-- Name: task_note_links task_note_links_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_note_links
    ADD CONSTRAINT task_note_links_pkey PRIMARY KEY (task_id, note_id);


--
-- Name: task_state task_state_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_state
    ADD CONSTRAINT task_state_pkey PRIMARY KEY (id);


--
-- Name: task_user_state task_user_state_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_user_state
    ADD CONSTRAINT task_user_state_pkey PRIMARY KEY (task_id, user_id);


--
-- Name: tasks tasks_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.tasks
    ADD CONSTRAINT tasks_pkey PRIMARY KEY (id);


--
-- Name: tool_actions tool_actions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.tool_actions
    ADD CONSTRAINT tool_actions_pkey PRIMARY KEY (id);


--
-- Name: topics_config topics_config_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.topics_config
    ADD CONSTRAINT topics_config_pkey PRIMARY KEY (id);


--
-- Name: topics_config topics_config_topic_unique; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.topics_config
    ADD CONSTRAINT topics_config_topic_unique UNIQUE (topic);


--
-- Name: trajectory_runs trajectory_runs_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.trajectory_runs
    ADD CONSTRAINT trajectory_runs_pkey PRIMARY KEY (id);


--
-- Name: user_model_bindings user_model_bindings_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.user_model_bindings
    ADD CONSTRAINT user_model_bindings_pkey PRIMARY KEY (user_id, topic);


--
-- Name: user_quotas user_quotas_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.user_quotas
    ADD CONSTRAINT user_quotas_pkey PRIMARY KEY (user_id);


--
-- Name: skill_permissions user_skill_action_unique; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skill_permissions
    ADD CONSTRAINT user_skill_action_unique UNIQUE (user_id, skill_id, action);


--
-- Name: users users_email_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_email_key UNIQUE (email);


--
-- Name: users users_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_pkey PRIMARY KEY (id);


--
-- Name: users users_username_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_username_key UNIQUE (username);


--
-- Name: vault vault_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vault
    ADD CONSTRAINT vault_pkey PRIMARY KEY (id);


--
-- Name: verification_evidence verification_evidence_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.verification_evidence
    ADD CONSTRAINT verification_evidence_pkey PRIMARY KEY (id);


--
-- Name: workspace_deletions workspace_deletions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_deletions
    ADD CONSTRAINT workspace_deletions_pkey PRIMARY KEY (workspace_id);


--
-- Name: workspace_invites workspace_invites_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_invites
    ADD CONSTRAINT workspace_invites_pkey PRIMARY KEY (id);


--
-- Name: workspace_invites workspace_invites_token_hash_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_invites
    ADD CONSTRAINT workspace_invites_token_hash_key UNIQUE (token_hash);


--
-- Name: workspace_members workspace_members_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_members
    ADD CONSTRAINT workspace_members_pkey PRIMARY KEY (workspace_id, user_id);


--
-- Name: workspace_models workspace_models_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_models
    ADD CONSTRAINT workspace_models_pkey PRIMARY KEY (workspace_id, scope, name, slot);


--
-- Name: workspace_project_repos workspace_project_repos_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_project_repos
    ADD CONSTRAINT workspace_project_repos_pkey PRIMARY KEY (workspace_id, root_path);


--
-- Name: workspace_projects workspace_projects_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_projects
    ADD CONSTRAINT workspace_projects_pkey PRIMARY KEY (workspace_id);


--
-- Name: workspace_repos workspace_repos_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_repos
    ADD CONSTRAINT workspace_repos_pkey PRIMARY KEY (id);


--
-- Name: workspace_settle_actions workspace_settle_actions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_settle_actions
    ADD CONSTRAINT workspace_settle_actions_pkey PRIMARY KEY (workspace_id);


--
-- Name: workspaces workspaces_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspaces
    ADD CONSTRAINT workspaces_pkey PRIMARY KEY (id);


--
-- Name: workspaces workspaces_user_id_slug_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspaces
    ADD CONSTRAINT workspaces_user_id_slug_key UNIQUE (user_id, slug);


--
-- Name: agent_approvals_pending_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX agent_approvals_pending_idx ON public.agent_approvals USING btree (status) WHERE (status = 'pending'::text);


--
-- Name: agent_approvals_user_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX agent_approvals_user_status_idx ON public.agent_approvals USING btree (user_id, status);


--
-- Name: agent_events_agent_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX agent_events_agent_id_idx ON public.agent_events USING btree (agent_id);


--
-- Name: agent_events_created_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX agent_events_created_at_idx ON public.agent_events USING btree (created_at);


--
-- Name: agent_events_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX agent_events_run_id_idx ON public.agent_events USING btree (run_id);


--
-- Name: agent_events_session_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX agent_events_session_id_idx ON public.agent_events USING btree (session_id);


--
-- Name: agent_events_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX agent_events_user_id_idx ON public.agent_events USING btree (user_id);


--
-- Name: agent_events_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX agent_events_workspace_id_idx ON public.agent_events USING btree (workspace_id);


--
-- Name: agents_created_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX agents_created_at_idx ON public.agents USING btree (created_at);


--
-- Name: agents_session_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX agents_session_id_idx ON public.agents USING btree (session_id);


--
-- Name: agents_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX agents_status_idx ON public.agents USING btree (status);


--
-- Name: agents_user_created_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX agents_user_created_idx ON public.agents USING btree (user_id, created_at);


--
-- Name: agents_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX agents_user_id_idx ON public.agents USING btree (user_id);


--
-- Name: agents_user_id_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX agents_user_id_workspace_id_idx ON public.agents USING btree (user_id, workspace_id);


--
-- Name: agents_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX agents_workspace_id_idx ON public.agents USING btree (workspace_id);


--
-- Name: api_tokens_revoked_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX api_tokens_revoked_at_idx ON public.api_tokens USING btree (revoked_at);


--
-- Name: api_tokens_token_hash_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX api_tokens_token_hash_idx ON public.api_tokens USING btree (token_hash);


--
-- Name: api_tokens_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX api_tokens_user_id_idx ON public.api_tokens USING btree (user_id);


--
-- Name: artifact_agent_refresh_owner_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX artifact_agent_refresh_owner_idx ON public.artifact_agent_refresh USING btree (owner_user_id);


--
-- Name: artifact_data_snapshots_source_id_captured_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX artifact_data_snapshots_source_id_captured_at_idx ON public.artifact_data_snapshots USING btree (source_id, captured_at DESC);


--
-- Name: artifact_data_sources_artifact_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX artifact_data_sources_artifact_id_idx ON public.artifact_data_sources USING btree (artifact_id);


--
-- Name: artifact_data_sources_artifact_id_name_uq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX artifact_data_sources_artifact_id_name_uq ON public.artifact_data_sources USING btree (artifact_id, name);


--
-- Name: artifact_data_sources_tool_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX artifact_data_sources_tool_id_idx ON public.artifact_data_sources USING btree (tool_id) WHERE (tool_id IS NOT NULL);


--
-- Name: artifact_exports_artifact_id_export_id_uq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX artifact_exports_artifact_id_export_id_uq ON public.artifact_exports USING btree (artifact_id, export_id);


--
-- Name: artifact_exports_artifact_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX artifact_exports_artifact_id_idx ON public.artifact_exports USING btree (artifact_id);


--
-- Name: artifact_share_links_artifact_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX artifact_share_links_artifact_id_idx ON public.artifact_share_links USING btree (artifact_id);


--
-- Name: artifact_share_links_token_hash_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX artifact_share_links_token_hash_idx ON public.artifact_share_links USING btree (token_hash);


--
-- Name: artifact_transforms_artifact_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX artifact_transforms_artifact_id_idx ON public.artifact_transforms USING btree (artifact_id);


--
-- Name: artifact_transforms_artifact_id_name_uq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX artifact_transforms_artifact_id_name_uq ON public.artifact_transforms USING btree (artifact_id, name);


--
-- Name: artifact_versions_artifact_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX artifact_versions_artifact_id_idx ON public.artifact_versions USING btree (artifact_id);


--
-- Name: artifact_versions_created_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX artifact_versions_created_at_idx ON public.artifact_versions USING btree (created_at);


--
-- Name: artifact_widgets_artifact_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX artifact_widgets_artifact_id_idx ON public.artifact_widgets USING btree (artifact_id);


--
-- Name: artifact_widgets_artifact_id_slot_uq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX artifact_widgets_artifact_id_slot_uq ON public.artifact_widgets USING btree (artifact_id, slot);


--
-- Name: artifacts_created_by_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX artifacts_created_by_user_id_idx ON public.artifacts USING btree (created_by_user_id);


--
-- Name: artifacts_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX artifacts_workspace_id_idx ON public.artifacts USING btree (workspace_id);


--
-- Name: artifacts_workspace_id_slug_uq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX artifacts_workspace_id_slug_uq ON public.artifacts USING btree (workspace_id, slug) WHERE (deleted_at IS NULL);


--
-- Name: audit_log_action_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_log_action_idx ON public.audit_log USING btree (action);


--
-- Name: audit_log_created_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_log_created_at_idx ON public.audit_log USING btree (created_at);


--
-- Name: audit_log_resource_type_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_log_resource_type_idx ON public.audit_log USING btree (resource_type);


--
-- Name: audit_log_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_log_user_id_idx ON public.audit_log USING btree (user_id);


--
-- Name: audit_log_ws_created_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_log_ws_created_idx ON public.audit_log USING btree (workspace_id, created_at DESC) WHERE (workspace_id IS NOT NULL);


--
-- Name: background_jobs_claim_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX background_jobs_claim_idx ON public.background_jobs USING btree (kind, status, seq);


--
-- Name: background_jobs_user_updated_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX background_jobs_user_updated_idx ON public.background_jobs USING btree (user_id, updated_at);


--
-- Name: capabilities_available_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX capabilities_available_idx ON public.capabilities USING btree (available);


--
-- Name: case_links_entity_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX case_links_entity_idx ON public.case_links USING btree (entity_type, entity_id);


--
-- Name: case_links_unique_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX case_links_unique_idx ON public.case_links USING btree (case_id, entity_type, entity_id);


--
-- Name: cases_external_key_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX cases_external_key_idx ON public.cases USING btree (COALESCE((workspace_id)::text, (user_id)::text), external_key) WHERE (external_key IS NOT NULL);


--
-- Name: cases_user_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX cases_user_status_idx ON public.cases USING btree (user_id, status, updated_at);


--
-- Name: cases_workspace_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX cases_workspace_status_idx ON public.cases USING btree (workspace_id, status, updated_at);


--
-- Name: channel_deliveries_due_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX channel_deliveries_due_idx ON public.channel_deliveries USING btree (status, next_attempt_at);


--
-- Name: channel_deliveries_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX channel_deliveries_user_idx ON public.channel_deliveries USING btree (user_id);


--
-- Name: channel_identities_channel_external_unique; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX channel_identities_channel_external_unique ON public.channel_identities USING btree (channel_type, external_id);


--
-- Name: channel_identities_channel_type_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX channel_identities_channel_type_idx ON public.channel_identities USING btree (channel_type);


--
-- Name: channel_identities_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX channel_identities_user_id_idx ON public.channel_identities USING btree (user_id);


--
-- Name: channel_link_codes_code_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX channel_link_codes_code_idx ON public.channel_link_codes USING btree (code);


--
-- Name: channel_link_codes_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX channel_link_codes_expires_at_idx ON public.channel_link_codes USING btree (expires_at);


--
-- Name: cleanup_audit_log_created_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX cleanup_audit_log_created_at_idx ON public.cleanup_audit_log USING btree (created_at DESC);


--
-- Name: cleanup_audit_log_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX cleanup_audit_log_user_id_idx ON public.cleanup_audit_log USING btree (user_id);


--
-- Name: compaction_entries_session_created_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX compaction_entries_session_created_idx ON public.compaction_entries USING btree (session_id, created_at);


--
-- Name: compaction_entries_session_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX compaction_entries_session_idx ON public.compaction_entries USING btree (session_id);


--
-- Name: companion_actions_due_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX companion_actions_due_idx ON public.companion_actions USING btree (status, created_at);


--
-- Name: companion_actions_request_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX companion_actions_request_idx ON public.companion_actions USING btree (goal_id, request_key);


--
-- Name: companion_actions_session_claim_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX companion_actions_session_claim_idx ON public.companion_actions USING btree (session_id) WHERE ((status = ANY (ARRAY['running'::text, 'unknown'::text])) AND (kind <> 'steer_session'::text));


--
-- Name: companion_activations_active_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX companion_activations_active_idx ON public.companion_activations USING btree ((true)) WHERE (status = ANY (ARRAY['queued'::text, 'launched'::text, 'unknown'::text]));


--
-- Name: companion_events_goal_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX companion_events_goal_idx ON public.companion_events USING btree (goal_id, seq);


--
-- Name: companion_events_pending_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX companion_events_pending_idx ON public.companion_events USING btree (consumed_at, seq);


--
-- Name: companion_events_stall_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX companion_events_stall_idx ON public.companion_events USING btree (goal_id, kind, source_id) WHERE (kind = 'stall'::text);


--
-- Name: companion_goals_request_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX companion_goals_request_idx ON public.companion_goals USING btree (user_id, workspace_id, request_key);


--
-- Name: companion_goals_scope_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX companion_goals_scope_idx ON public.companion_goals USING btree (user_id, workspace_id, state);


--
-- Name: companion_incidents_identity_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX companion_incidents_identity_idx ON public.companion_incidents USING btree (goal_id, session_id, fingerprint);


--
-- Name: companion_instructions_scope_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX companion_instructions_scope_idx ON public.companion_instructions USING btree (user_id, workspace_id, state);


--
-- Name: companion_links_goal_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX companion_links_goal_idx ON public.companion_session_links USING btree (goal_id);


--
-- Name: companion_links_pipeline_once_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX companion_links_pipeline_once_idx ON public.companion_session_links USING btree (goal_id, pipeline_id) WHERE (pipeline_id IS NOT NULL);


--
-- Name: companion_links_pipeline_owner_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX companion_links_pipeline_owner_idx ON public.companion_session_links USING btree (pipeline_id) WHERE ((pipeline_id IS NOT NULL) AND active AND (ownership = 'owner'::text));


--
-- Name: companion_links_session_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX companion_links_session_idx ON public.companion_session_links USING btree (session_id);


--
-- Name: companion_links_session_once_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX companion_links_session_once_idx ON public.companion_session_links USING btree (goal_id, session_id) WHERE (pipeline_id IS NULL);


--
-- Name: companion_links_session_owner_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX companion_links_session_owner_idx ON public.companion_session_links USING btree (session_id) WHERE ((pipeline_id IS NULL) AND active AND (ownership = 'owner'::text));


--
-- Name: companion_reports_deferred_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX companion_reports_deferred_idx ON public.companion_reports USING btree (deferred_until) WHERE (deferred_until IS NOT NULL);


--
-- Name: companion_reports_matter_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX companion_reports_matter_idx ON public.companion_reports USING btree (user_id, workspace_id, matter_key, created_at);


--
-- Name: companion_settings_scope_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX companion_settings_scope_idx ON public.companion_settings USING btree (user_id, workspace_id);


--
-- Name: companion_suggestions_scope_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX companion_suggestions_scope_idx ON public.companion_suggestions USING btree (user_id, workspace_id, state, created_at DESC);


--
-- Name: companion_wakes_active_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX companion_wakes_active_idx ON public.companion_wakes USING btree (settings_id) WHERE (status = ANY (ARRAY['running'::text, 'unknown'::text]));


--
-- Name: conformance_runs_created_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX conformance_runs_created_at_idx ON public.conformance_runs USING btree (created_at DESC);


--
-- Name: conformance_runs_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX conformance_runs_user_id_idx ON public.conformance_runs USING btree (user_id);


--
-- Name: contacts_external_key_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX contacts_external_key_idx ON public.contacts USING btree (COALESCE((workspace_id)::text, (user_id)::text), external_key) WHERE (external_key IS NOT NULL);


--
-- Name: contacts_organization_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX contacts_organization_idx ON public.contacts USING btree (organization_id);


--
-- Name: contacts_user_name_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX contacts_user_name_idx ON public.contacts USING btree (user_id, name);


--
-- Name: contacts_workspace_name_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX contacts_workspace_name_idx ON public.contacts USING btree (workspace_id, name);


--
-- Name: context_hooks_builtin_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX context_hooks_builtin_idx ON public.context_hooks USING btree (user_id, builtin);


--
-- Name: context_hooks_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX context_hooks_user_idx ON public.context_hooks USING btree (user_id);


--
-- Name: context_turns_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX context_turns_user_idx ON public.context_turns USING btree (user_id, created_at);


--
-- Name: cost_log_created_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX cost_log_created_at_idx ON public.cost_log USING btree (created_at);


--
-- Name: cost_log_model_name_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX cost_log_model_name_idx ON public.cost_log USING btree (model_name);


--
-- Name: cost_log_session_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX cost_log_session_id_idx ON public.cost_log USING btree (session_id);


--
-- Name: cost_log_user_created_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX cost_log_user_created_idx ON public.cost_log USING btree (user_id, created_at);


--
-- Name: cost_log_ws_funding_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX cost_log_ws_funding_idx ON public.cost_log USING btree (workspace_id, funding, created_at) WHERE (workspace_id IS NOT NULL);


--
-- Name: documents_category_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX documents_category_idx ON public.documents USING btree (category);


--
-- Name: documents_created_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX documents_created_at_idx ON public.documents USING btree (created_at);


--
-- Name: documents_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX documents_status_idx ON public.documents USING btree (status);


--
-- Name: documents_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX documents_user_id_idx ON public.documents USING btree (user_id);


--
-- Name: documents_user_id_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX documents_user_id_workspace_id_idx ON public.documents USING btree (user_id, workspace_id);


--
-- Name: documents_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX documents_workspace_id_idx ON public.documents USING btree (workspace_id);


--
-- Name: email_channel_messages_address_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX email_channel_messages_address_idx ON public.email_channel_messages USING btree (account_id, address, created_at);


--
-- Name: email_channel_messages_header_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX email_channel_messages_header_idx ON public.email_channel_messages USING btree (account_id, message_id_header);


--
-- Name: email_channel_messages_mail_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX email_channel_messages_mail_idx ON public.email_channel_messages USING btree (mail_message_id);


--
-- Name: email_channel_messages_thread_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX email_channel_messages_thread_idx ON public.email_channel_messages USING btree (account_id, thread_key, created_at);


--
-- Name: email_handled_message_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX email_handled_message_idx ON public.email_handled USING btree (user_id, provider, message_id);


--
-- Name: email_handled_recent_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX email_handled_recent_idx ON public.email_handled USING btree (user_id, created_at);


--
-- Name: email_index_message_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX email_index_message_idx ON public.email_index USING btree (user_id, provider, account, message_id);


--
-- Name: email_index_received_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX email_index_received_idx ON public.email_index USING btree (user_id, provider, account, received_at);


--
-- Name: email_index_state_due_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX email_index_state_due_idx ON public.email_index_state USING btree (next_sync_at);


--
-- Name: email_index_state_mailbox_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX email_index_state_mailbox_idx ON public.email_index_state USING btree (user_id, provider, account);


--
-- Name: email_snoozes_due_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX email_snoozes_due_idx ON public.email_snoozes USING btree (wake_at);


--
-- Name: email_snoozes_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX email_snoozes_user_idx ON public.email_snoozes USING btree (user_id, wake_at);


--
-- Name: email_triage_labels_message_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX email_triage_labels_message_idx ON public.email_triage_labels USING btree (user_id, provider, message_id);


--
-- Name: email_triage_labels_sender_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX email_triage_labels_sender_idx ON public.email_triage_labels USING btree (user_id, from_email);


--
-- Name: embeddings_content_tsv_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX embeddings_content_tsv_idx ON public.embeddings USING gin (content_tsv);


--
-- Name: embeddings_dedup_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX embeddings_dedup_idx ON public.embeddings USING btree (purpose, source_id, content_sha256, user_id, workspace_id) NULLS NOT DISTINCT;


--
-- Name: embeddings_doc_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX embeddings_doc_id_idx ON public.embeddings USING btree (doc_id);


--
-- Name: embeddings_embedding_version_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX embeddings_embedding_version_idx ON public.embeddings USING btree (embedding_version);


--
-- Name: embeddings_last_accessed_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX embeddings_last_accessed_at_idx ON public.embeddings USING btree (last_accessed_at);


--
-- Name: embeddings_parent_chunk_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX embeddings_parent_chunk_idx ON public.embeddings USING btree (parent_chunk_id);


--
-- Name: embeddings_purpose_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX embeddings_purpose_idx ON public.embeddings USING btree (purpose);


--
-- Name: embeddings_repo_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX embeddings_repo_id_idx ON public.embeddings USING btree (repo_id);


--
-- Name: embeddings_section_path_gin_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX embeddings_section_path_gin_idx ON public.embeddings USING gin (section_path);


--
-- Name: embeddings_source_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX embeddings_source_id_idx ON public.embeddings USING btree (source_id);


--
-- Name: embeddings_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX embeddings_user_id_idx ON public.embeddings USING btree (user_id);


--
-- Name: embeddings_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX embeddings_workspace_id_idx ON public.embeddings USING btree (workspace_id);


--
-- Name: embeddings_ws_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX embeddings_ws_idx ON public.embeddings USING btree (workspace_id) WHERE (workspace_id IS NOT NULL);


--
-- Name: eval_runs_created_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX eval_runs_created_at_idx ON public.eval_runs USING btree (created_at DESC);


--
-- Name: eval_runs_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX eval_runs_user_id_idx ON public.eval_runs USING btree (user_id);


--
-- Name: file_leases_expires_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX file_leases_expires_idx ON public.file_leases USING btree (expires_at);


--
-- Name: form_links_token_hash_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX form_links_token_hash_idx ON public.form_links USING btree (token_hash);


--
-- Name: form_links_type_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX form_links_type_idx ON public.form_links USING btree (record_type_id);


--
-- Name: group_channel_feedback_uniq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX group_channel_feedback_uniq ON public.group_channel_feedback USING btree (group_channel_id, message_id, user_id);


--
-- Name: group_channel_rooms_session_uniq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX group_channel_rooms_session_uniq ON public.group_channel_rooms USING btree (session_id);


--
-- Name: group_channels_channel_uniq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX group_channels_channel_uniq ON public.group_channels USING btree (channel_type, channel_id);


--
-- Name: group_channels_owner_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX group_channels_owner_idx ON public.group_channels USING btree (owner_user_id);


--
-- Name: group_channels_workspace_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX group_channels_workspace_idx ON public.group_channels USING btree (workspace_id) WHERE (workspace_id IS NOT NULL);


--
-- Name: heartbeat_checks_hook_checked_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX heartbeat_checks_hook_checked_idx ON public.heartbeat_checks USING btree (hook_id, checked_at);


--
-- Name: heartbeat_checks_user_checked_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX heartbeat_checks_user_checked_idx ON public.heartbeat_checks USING btree (user_id, checked_at);


--
-- Name: hook_executions_created_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX hook_executions_created_at_idx ON public.hook_executions USING btree (created_at);


--
-- Name: hook_executions_hook_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX hook_executions_hook_id_idx ON public.hook_executions USING btree (hook_id);


--
-- Name: hook_executions_recurring_task_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX hook_executions_recurring_task_id_idx ON public.hook_executions USING btree (recurring_task_id);


--
-- Name: hook_executions_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX hook_executions_status_idx ON public.hook_executions USING btree (status);


--
-- Name: hook_executions_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX hook_executions_user_id_idx ON public.hook_executions USING btree (user_id);


--
-- Name: hook_thread_sessions_last_used_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX hook_thread_sessions_last_used_idx ON public.hook_thread_sessions USING btree (last_used_at);


--
-- Name: hooks_is_enabled_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX hooks_is_enabled_idx ON public.hooks USING btree (is_enabled);


--
-- Name: hooks_next_run_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX hooks_next_run_at_idx ON public.hooks USING btree (next_run_at);


--
-- Name: hooks_trigger_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX hooks_trigger_idx ON public.hooks USING btree (trigger);


--
-- Name: hooks_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX hooks_user_id_idx ON public.hooks USING btree (user_id);


--
-- Name: hooks_user_id_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX hooks_user_id_workspace_id_idx ON public.hooks USING btree (user_id, workspace_id);


--
-- Name: hooks_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX hooks_workspace_id_idx ON public.hooks USING btree (workspace_id);


--
-- Name: impersonation_sessions_actor_hash_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX impersonation_sessions_actor_hash_idx ON public.impersonation_sessions USING btree (actor_session_hash);


--
-- Name: impersonation_sessions_actor_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX impersonation_sessions_actor_idx ON public.impersonation_sessions USING btree (actor_user_id);


--
-- Name: impersonation_sessions_ended_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX impersonation_sessions_ended_at_idx ON public.impersonation_sessions USING btree (ended_at);


--
-- Name: impersonation_sessions_target_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX impersonation_sessions_target_idx ON public.impersonation_sessions USING btree (target_user_id);


--
-- Name: index_backlog_owner_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX index_backlog_owner_idx ON public.index_backlog USING btree (owner_user_id);


--
-- Name: inline_ui_blocks_session_created_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inline_ui_blocks_session_created_idx ON public.inline_ui_blocks USING btree (session_id, created_at);


--
-- Name: inline_ui_blocks_session_run_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inline_ui_blocks_session_run_idx ON public.inline_ui_blocks USING btree (session_id, run_id);


--
-- Name: knowledge_links_from_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX knowledge_links_from_idx ON public.knowledge_links USING btree (user_id, from_type, from_id);


--
-- Name: knowledge_links_ref_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX knowledge_links_ref_idx ON public.knowledge_links USING btree (user_id, to_ref);


--
-- Name: knowledge_links_to_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX knowledge_links_to_idx ON public.knowledge_links USING btree (user_id, to_type, to_id);


--
-- Name: knowledge_links_unique_edge_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX knowledge_links_unique_edge_idx ON public.knowledge_links USING btree (user_id, workspace_id, from_type, from_id, to_ref, link_type) NULLS NOT DISTINCT;


--
-- Name: knowledge_links_unresolved_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX knowledge_links_unresolved_idx ON public.knowledge_links USING btree (user_id, to_ref) WHERE (to_id IS NULL);


--
-- Name: knowledge_links_workspace_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX knowledge_links_workspace_idx ON public.knowledge_links USING btree (workspace_id);


--
-- Name: knowledge_links_ws_to_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX knowledge_links_ws_to_idx ON public.knowledge_links USING btree (workspace_id, to_type, to_id);


--
-- Name: kv_queue_pop_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX kv_queue_pop_idx ON public.kv_queue USING btree (queue, score, seq);


--
-- Name: kv_store_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX kv_store_expires_at_idx ON public.kv_store USING btree (expires_at) WHERE (expires_at IS NOT NULL);


--
-- Name: mail_accounts_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX mail_accounts_user_idx ON public.mail_accounts USING btree (user_id);


--
-- Name: mail_accounts_workspace_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX mail_accounts_workspace_idx ON public.mail_accounts USING btree (workspace_id);


--
-- Name: mail_messages_account_date_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX mail_messages_account_date_idx ON public.mail_messages USING btree (account_id, date);


--
-- Name: mail_messages_received_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX mail_messages_received_idx ON public.mail_messages USING btree (account_id, message_id_header) WHERE ((status = 'received'::text) AND (message_id_header IS NOT NULL));


--
-- Name: mail_messages_remote_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX mail_messages_remote_idx ON public.mail_messages USING btree (account_id, remote_id) WHERE (remote_id IS NOT NULL);


--
-- Name: memories_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX memories_expires_at_idx ON public.memories USING btree (expires_at) WHERE (expires_at IS NOT NULL);


--
-- Name: memories_superseded_by_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX memories_superseded_by_idx ON public.memories USING btree (superseded_by);


--
-- Name: memories_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX memories_user_idx ON public.memories USING btree (user_id);


--
-- Name: memories_user_scope_type_active_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX memories_user_scope_type_active_idx ON public.memories USING btree (user_id, agent_scope, fact_type) WHERE (superseded_by IS NULL);


--
-- Name: memories_valid_until_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX memories_valid_until_idx ON public.memories USING btree (valid_until) WHERE (valid_until IS NOT NULL);


--
-- Name: memories_workspace_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX memories_workspace_idx ON public.memories USING btree (workspace_id) WHERE (workspace_id IS NOT NULL);


--
-- Name: messages_agent_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX messages_agent_id_idx ON public.messages USING btree (agent_id);


--
-- Name: messages_created_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX messages_created_at_idx ON public.messages USING btree (created_at);


--
-- Name: messages_session_created_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX messages_session_created_idx ON public.messages USING btree (session_id, created_at, id);


--
-- Name: model_config_org_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_config_org_id_idx ON public.model_config USING btree (org_id);


--
-- Name: model_config_owner_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_config_owner_user_id_idx ON public.model_config USING btree (owner_user_id);


--
-- Name: model_config_provider_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_config_provider_idx ON public.model_config USING btree (provider);


--
-- Name: model_config_topics_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_config_topics_idx ON public.model_config USING gin (topics);


--
-- Name: monitors_due_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX monitors_due_idx ON public.monitors USING btree (status, next_check_at);


--
-- Name: monitors_session_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX monitors_session_idx ON public.monitors USING btree (session_id, user_id);


--
-- Name: note_edit_proposals_pending_key_uidx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX note_edit_proposals_pending_key_uidx ON public.note_edit_proposals USING btree (note_id, COALESCE((session_id)::text, proposer_key)) WHERE (status = 'pending'::text);


--
-- Name: note_edit_proposals_ws_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX note_edit_proposals_ws_status_idx ON public.note_edit_proposals USING btree (workspace_id, status);


--
-- Name: note_revisions_note_created_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX note_revisions_note_created_idx ON public.note_revisions USING btree (note_id, created_at DESC);


--
-- Name: note_revisions_ws_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX note_revisions_ws_idx ON public.note_revisions USING btree (workspace_id);


--
-- Name: notes_active_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX notes_active_idx ON public.notes USING btree (user_id, updated_at) WHERE (archived_at IS NULL);


--
-- Name: notes_archived_source_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX notes_archived_source_idx ON public.notes USING btree ((('note:'::text || (id)::text))) WHERE (archived_at IS NOT NULL);


--
-- Name: notes_date_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX notes_date_idx ON public.notes USING btree (user_id, note_date);


--
-- Name: notes_tags_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX notes_tags_idx ON public.notes USING gin (tags);


--
-- Name: notes_user_kind_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX notes_user_kind_idx ON public.notes USING btree (user_id, note_kind);


--
-- Name: notes_user_slug_uidx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX notes_user_slug_uidx ON public.notes USING btree (user_id, slug) WHERE (workspace_id IS NULL);


--
-- Name: notes_user_ws_slug_uidx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX notes_user_ws_slug_uidx ON public.notes USING btree (user_id, workspace_id, slug) WHERE (workspace_id IS NOT NULL);


--
-- Name: notes_ws_slug_uidx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX notes_ws_slug_uidx ON public.notes USING btree (workspace_id, slug) WHERE (workspace_id IS NOT NULL);


--
-- Name: notification_destinations_uniq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX notification_destinations_uniq ON public.notification_destinations USING btree (channel_type, channel_id, org_id) NULLS NOT DISTINCT;


--
-- Name: notifications_created_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX notifications_created_at_idx ON public.notifications USING btree (created_at);


--
-- Name: notifications_read_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX notifications_read_idx ON public.notifications USING btree (read);


--
-- Name: notifications_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX notifications_user_id_idx ON public.notifications USING btree (user_id);


--
-- Name: notifications_user_id_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX notifications_user_id_workspace_id_idx ON public.notifications USING btree (user_id, workspace_id);


--
-- Name: notifications_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX notifications_workspace_id_idx ON public.notifications USING btree (workspace_id);


--
-- Name: org_members_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX org_members_user_id_idx ON public.org_members USING btree (user_id);


--
-- Name: org_sso_config_saml_enabled_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX org_sso_config_saml_enabled_idx ON public.org_sso_config USING btree (saml_enabled) WHERE (saml_enabled = true);


--
-- Name: org_sso_config_scim_enabled_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX org_sso_config_scim_enabled_idx ON public.org_sso_config USING btree (scim_enabled) WHERE (scim_enabled = true);


--
-- Name: organizations_created_by_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX organizations_created_by_idx ON public.organizations USING btree (created_by);


--
-- Name: organizations_slug_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX organizations_slug_idx ON public.organizations USING btree (slug);


--
-- Name: permission_requests_agent_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX permission_requests_agent_id_idx ON public.permission_requests USING btree (agent_id);


--
-- Name: permission_requests_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX permission_requests_status_idx ON public.permission_requests USING btree (status);


--
-- Name: permission_requests_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX permission_requests_user_id_idx ON public.permission_requests USING btree (user_id);


--
-- Name: permission_requests_ws_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX permission_requests_ws_idx ON public.permission_requests USING btree (workspace_id) WHERE (workspace_id IS NOT NULL);


--
-- Name: pipeline_checkpoints_pipeline_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX pipeline_checkpoints_pipeline_idx ON public.pipeline_checkpoints USING btree (pipeline_id, seq);


--
-- Name: pipeline_edges_from_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX pipeline_edges_from_idx ON public.pipeline_edges USING btree (pipeline_id, from_node_key, ordinal);


--
-- Name: pipeline_nodes_pipeline_key_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX pipeline_nodes_pipeline_key_idx ON public.pipeline_nodes USING btree (pipeline_id, node_key);


--
-- Name: pipelines_user_id_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX pipelines_user_id_workspace_id_idx ON public.pipelines USING btree (user_id, workspace_id);


--
-- Name: pipelines_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX pipelines_workspace_id_idx ON public.pipelines USING btree (workspace_id);


--
-- Name: plan_items_pipeline_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX plan_items_pipeline_idx ON public.plan_items USING btree (pipeline_id, ordinal);


--
-- Name: plugin_items_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX plugin_items_user_idx ON public.plugin_items USING btree (user_id);


--
-- Name: plugin_revocations_active_key_uq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX plugin_revocations_active_key_uq ON public.plugin_revocations USING btree (key_id) WHERE ((kind = 'key'::text) AND (cleared_at IS NULL));


--
-- Name: plugin_revocations_active_package_uq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX plugin_revocations_active_package_uq ON public.plugin_revocations USING btree (name, version) WHERE ((kind = 'package'::text) AND (cleared_at IS NULL));


--
-- Name: plugin_store_key_uq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX plugin_store_key_uq ON public.plugin_store USING btree (package_name, user_id, workspace_id, key) NULLS NOT DISTINCT;


--
-- Name: plugin_store_usage_uq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX plugin_store_usage_uq ON public.plugin_store_usage USING btree (package_name, user_id, workspace_id) NULLS NOT DISTINCT;


--
-- Name: plugin_store_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX plugin_store_user_idx ON public.plugin_store USING btree (user_id);


--
-- Name: plugin_store_workspace_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX plugin_store_workspace_idx ON public.plugin_store USING btree (workspace_id) WHERE (workspace_id IS NOT NULL);


--
-- Name: profiles_name_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX profiles_name_idx ON public.profiles USING btree (name);


--
-- Name: profiles_user_category_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX profiles_user_category_idx ON public.profiles USING btree (user_id, category);


--
-- Name: profiles_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX profiles_user_id_idx ON public.profiles USING btree (user_id);


--
-- Name: push_tokens_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX push_tokens_user_id_idx ON public.push_tokens USING btree (user_id);


--
-- Name: record_types_key_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX record_types_key_idx ON public.record_types USING btree (COALESCE((workspace_id)::text, (user_id)::text), key);


--
-- Name: record_types_workspace_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX record_types_workspace_idx ON public.record_types USING btree (workspace_id);


--
-- Name: records_external_key_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX records_external_key_idx ON public.records USING btree (COALESCE((workspace_id)::text, (user_id)::text), external_key) WHERE (external_key IS NOT NULL);


--
-- Name: records_type_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX records_type_idx ON public.records USING btree (type_id, updated_at);


--
-- Name: records_workspace_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX records_workspace_idx ON public.records USING btree (workspace_id);


--
-- Name: recurring_tasks_next_run_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX recurring_tasks_next_run_idx ON public.recurring_tasks USING btree (next_run_at);


--
-- Name: recurring_tasks_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX recurring_tasks_user_id_idx ON public.recurring_tasks USING btree (user_id);


--
-- Name: remote_spaces_host_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX remote_spaces_host_idx ON public.remote_spaces USING btree (host_instance_id);


--
-- Name: remote_spaces_live_uidx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX remote_spaces_live_uidx ON public.remote_spaces USING btree (user_id, host_instance_id, space_id) WHERE (left_at IS NULL);


--
-- Name: room_feedback_session_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX room_feedback_session_idx ON public.room_feedback USING btree (session_id);


--
-- Name: room_members_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX room_members_user_idx ON public.room_members USING btree (user_id);


--
-- Name: room_modes_unprompted_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX room_modes_unprompted_idx ON public.room_modes USING btree (mode) WHERE (mode <> 'mention'::text);


--
-- Name: run_events_run_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX run_events_run_idx ON public.run_events USING btree (run_id);


--
-- Name: run_events_run_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX run_events_run_seq_idx ON public.run_events USING btree (run_id, seq);


--
-- Name: run_events_subject_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX run_events_subject_idx ON public.run_events USING btree (subject_id);


--
-- Name: scan_folder_files_key_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX scan_folder_files_key_idx ON public.scan_folder_files USING btree (folder_id, key);


--
-- Name: scan_folders_path_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX scan_folders_path_idx ON public.scan_folders USING btree (path);


--
-- Name: scan_folders_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX scan_folders_user_idx ON public.scan_folders USING btree (user_id);


--
-- Name: scan_folders_workspace_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX scan_folders_workspace_idx ON public.scan_folders USING btree (workspace_id);


--
-- Name: self_changes_session_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX self_changes_session_idx ON public.self_changes USING btree (session_id, created_at);


--
-- Name: session_file_products_cursor_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX session_file_products_cursor_idx ON public.session_file_products USING btree (session_id, first_event_id DESC);


--
-- Name: session_followups_waiting; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX session_followups_waiting ON public.session_followups USING btree (session_id, owner_id, "position") WHERE (status = ANY (ARRAY['pending'::text, 'dispatching'::text, 'interrupted'::text]));


--
-- Name: session_guest_links_session; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX session_guest_links_session ON public.session_guest_links USING btree (session_id);


--
-- Name: session_guest_messages_link; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX session_guest_messages_link ON public.session_guest_messages USING btree (link_id);


--
-- Name: session_guest_messages_waiting; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX session_guest_messages_waiting ON public.session_guest_messages USING btree (session_id, created_at) WHERE (status = 'waiting'::text);


--
-- Name: session_pull_requests_due_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX session_pull_requests_due_idx ON public.session_pull_requests USING btree (next_check_at) WHERE (state <> 'merged'::text);


--
-- Name: session_pull_requests_uq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX session_pull_requests_uq ON public.session_pull_requests USING btree (session_id, lower(repo), number);


--
-- Name: session_settle_log_session_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX session_settle_log_session_idx ON public.session_settle_log USING btree (session_id, created_at);


--
-- Name: sessions_group_channel_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX sessions_group_channel_idx ON public.sessions USING btree (group_channel_id) WHERE (group_channel_id IS NOT NULL);


--
-- Name: sessions_group_thread_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX sessions_group_thread_idx ON public.sessions USING btree (group_channel_id, thread_id) WHERE (group_channel_id IS NOT NULL);


--
-- Name: sessions_unpinned_updated_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX sessions_unpinned_updated_at_idx ON public.sessions USING btree (updated_at) WHERE (pinned = false);


--
-- Name: sessions_user_channel_active_uniq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX sessions_user_channel_active_uniq_idx ON public.sessions USING btree (user_id, channel_type, channel_id) WHERE ((status = 'active'::public.session_status) AND (channel_type = ANY (ARRAY['telegram'::text, 'slack'::text, 'whatsapp'::text, 'teams'::text, 'discord'::text, 'mattermost'::text])) AND (group_channel_id IS NULL));


--
-- Name: sessions_user_group_thread_active_uniq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX sessions_user_group_thread_active_uniq_idx ON public.sessions USING btree (user_id, group_channel_id, thread_id) WHERE ((status = 'active'::public.session_status) AND (group_channel_id IS NOT NULL));


--
-- Name: sessions_user_id_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX sessions_user_id_workspace_id_idx ON public.sessions USING btree (user_id, workspace_id);


--
-- Name: sessions_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX sessions_workspace_id_idx ON public.sessions USING btree (workspace_id);


--
-- Name: sessions_ws_rooms_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX sessions_ws_rooms_idx ON public.sessions USING btree (workspace_id) WHERE (kind = 'room'::text);


--
-- Name: settings_category_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX settings_category_idx ON public.settings USING btree (category);


--
-- Name: skill_permissions_skill_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX skill_permissions_skill_id_idx ON public.skill_permissions USING btree (skill_id);


--
-- Name: skill_permissions_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX skill_permissions_user_id_idx ON public.skill_permissions USING btree (user_id);


--
-- Name: skill_proposals_fingerprint_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX skill_proposals_fingerprint_idx ON public.skill_proposals USING btree (fingerprint);


--
-- Name: skill_proposals_merged_into_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX skill_proposals_merged_into_idx ON public.skill_proposals USING btree (merged_into_id);


--
-- Name: skill_proposals_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX skill_proposals_status_idx ON public.skill_proposals USING btree (status);


--
-- Name: skill_proposals_target_skill_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX skill_proposals_target_skill_idx ON public.skill_proposals USING btree (target_skill_id);


--
-- Name: skill_proposals_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX skill_proposals_user_idx ON public.skill_proposals USING btree (user_id);


--
-- Name: skill_proposals_workspace_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX skill_proposals_workspace_idx ON public.skill_proposals USING btree (workspace_id) WHERE (workspace_id IS NOT NULL);


--
-- Name: skill_registry_installs_owner_listing_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX skill_registry_installs_owner_listing_idx ON public.skill_registry_installs USING btree (owner_key, registry, registry_url_sha256, name);


--
-- Name: skill_selections_workspace_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX skill_selections_workspace_idx ON public.skill_selections USING btree (workspace_id) WHERE (workspace_id IS NOT NULL);


--
-- Name: skill_topic_unique; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX skill_topic_unique ON public.skill_topic_assignments USING btree (skill_id, topic);


--
-- Name: skills_always_inject_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX skills_always_inject_idx ON public.skills USING btree (always_inject) WHERE (always_inject = true);


--
-- Name: skills_last_used_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX skills_last_used_idx ON public.skills USING btree (last_used_at);


--
-- Name: skills_org_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX skills_org_id_idx ON public.skills USING btree (org_id);


--
-- Name: skills_workspace_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX skills_workspace_idx ON public.skills USING btree (workspace_id) WHERE (workspace_id IS NOT NULL);


--
-- Name: space_change_calls_workspace_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX space_change_calls_workspace_idx ON public.space_change_calls USING btree (workspace_id);


--
-- Name: space_changes_number_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX space_changes_number_idx ON public.space_changes USING btree (workspace_id, number);


--
-- Name: space_changes_one_running_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX space_changes_one_running_idx ON public.space_changes USING btree (connection_id) WHERE ((state = 'running'::text) OR ((state = 'unclear'::text) AND (resolved_at IS NULL)));


--
-- Name: space_changes_open_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX space_changes_open_idx ON public.space_changes USING btree (connection_id, state) WHERE (state = ANY (ARRAY['waiting'::text, 'approved'::text, 'running'::text]));


--
-- Name: space_changes_untold_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX space_changes_untold_idx ON public.space_changes USING btree (session_id) WHERE ((finished_at IS NOT NULL) AND (told_at IS NULL));


--
-- Name: space_connection_tools_workspace_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX space_connection_tools_workspace_idx ON public.space_connection_tools USING btree (workspace_id);


--
-- Name: space_connections_name_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX space_connections_name_idx ON public.space_connections USING btree (workspace_id, lower(name));


--
-- Name: space_memory_ws_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX space_memory_ws_idx ON public.space_memory USING btree (workspace_id, created_at DESC) WHERE (retracted_at IS NULL);


--
-- Name: spend_budgets_group_channel_uniq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX spend_budgets_group_channel_uniq ON public.spend_budgets USING btree (scope_ref, period) WHERE (scope_kind = 'group_channel'::text);


--
-- Name: spend_budgets_scope_uniq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX spend_budgets_scope_uniq ON public.spend_budgets USING btree (user_id, scope_kind, scope_ref, period) NULLS NOT DISTINCT;


--
-- Name: spend_budgets_space_uniq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX spend_budgets_space_uniq ON public.spend_budgets USING btree (scope_kind, scope_ref, period) WHERE (scope_kind = ANY (ARRAY['space'::text, 'space_member'::text]));


--
-- Name: swarm_nodes_brief_hash_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX swarm_nodes_brief_hash_idx ON public.swarm_nodes USING btree (brief_hash);


--
-- Name: swarm_nodes_detached_pending_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX swarm_nodes_detached_pending_idx ON public.swarm_nodes USING btree (parent_node_id) WHERE ((spawn_mode = 'detach'::text) AND (collected_at IS NULL));


--
-- Name: swarm_nodes_parent_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX swarm_nodes_parent_idx ON public.swarm_nodes USING btree (parent_node_id);


--
-- Name: swarm_nodes_root_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX swarm_nodes_root_idx ON public.swarm_nodes USING btree (root_session_id);


--
-- Name: swarm_nodes_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX swarm_nodes_status_idx ON public.swarm_nodes USING btree (status);


--
-- Name: swarm_nodes_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX swarm_nodes_user_id_idx ON public.swarm_nodes USING btree (user_id);


--
-- Name: swarm_nodes_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX swarm_nodes_workspace_id_idx ON public.swarm_nodes USING btree (workspace_id);


--
-- Name: task_comments_task_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX task_comments_task_idx ON public.task_comments USING btree (task_id, created_at);


--
-- Name: task_lists_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX task_lists_user_idx ON public.task_lists USING btree (user_id);


--
-- Name: task_lists_workspace_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX task_lists_workspace_idx ON public.task_lists USING btree (workspace_id);


--
-- Name: task_note_links_anchor_uidx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX task_note_links_anchor_uidx ON public.task_note_links USING btree (note_id, anchor) WHERE (anchor IS NOT NULL);


--
-- Name: task_note_links_note_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX task_note_links_note_idx ON public.task_note_links USING btree (note_id);


--
-- Name: task_state_owner_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX task_state_owner_status_idx ON public.task_state USING btree (owner_agent, status);


--
-- Name: task_state_session_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX task_state_session_idx ON public.task_state USING btree (session_id, created_at DESC);


--
-- Name: task_state_swarm_node_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX task_state_swarm_node_idx ON public.task_state USING btree (swarm_node_id);


--
-- Name: task_user_state_user_day_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX task_user_state_user_day_idx ON public.task_user_state USING btree (user_id, my_day_on) WHERE (my_day_on IS NOT NULL);


--
-- Name: tasks_assignee_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX tasks_assignee_user_idx ON public.tasks USING btree (assignee_ref, status) WHERE (assignee_kind = 'user'::text);


--
-- Name: tasks_due_reminder_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX tasks_due_reminder_idx ON public.tasks USING btree (remind_at) WHERE ((remind_at IS NOT NULL) AND (reminded_at IS NULL));


--
-- Name: tasks_parent_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX tasks_parent_idx ON public.tasks USING btree (parent_id);


--
-- Name: tasks_user_assignee_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX tasks_user_assignee_idx ON public.tasks USING btree (user_id, assignee_kind, assignee_ref, status);


--
-- Name: tasks_user_status_due_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX tasks_user_status_due_idx ON public.tasks USING btree (user_id, status, due_at);


--
-- Name: tool_actions_pipeline_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX tool_actions_pipeline_idx ON public.tool_actions USING btree (user_id, pipeline_id);


--
-- Name: tool_actions_recovery_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX tool_actions_recovery_idx ON public.tool_actions USING btree (user_id, session_id, reviewed_at);


--
-- Name: trajectory_runs_outcome_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX trajectory_runs_outcome_idx ON public.trajectory_runs USING btree (outcome);


--
-- Name: trajectory_runs_session_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX trajectory_runs_session_idx ON public.trajectory_runs USING btree (root_session_id);


--
-- Name: trajectory_runs_started_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX trajectory_runs_started_at_idx ON public.trajectory_runs USING btree (started_at);


--
-- Name: trajectory_runs_user_id_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX trajectory_runs_user_id_workspace_id_idx ON public.trajectory_runs USING btree (user_id, workspace_id);


--
-- Name: trajectory_runs_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX trajectory_runs_user_idx ON public.trajectory_runs USING btree (user_id);


--
-- Name: trajectory_runs_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX trajectory_runs_workspace_id_idx ON public.trajectory_runs USING btree (workspace_id);


--
-- Name: user_model_bindings_model_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX user_model_bindings_model_idx ON public.user_model_bindings USING btree (model_name);


--
-- Name: users_remote_ref_uidx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX users_remote_ref_uidx ON public.users USING btree (remote_instance_id, remote_user_ref) WHERE (kind = 'remote'::text);


--
-- Name: vault_name_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX vault_name_idx ON public.vault USING btree (name);


--
-- Name: vault_scope_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX vault_scope_idx ON public.vault USING btree (scope);


--
-- Name: vault_type_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX vault_type_idx ON public.vault USING btree (credential_type);


--
-- Name: vault_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX vault_user_id_idx ON public.vault USING btree (user_id);


--
-- Name: vault_user_id_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX vault_user_id_workspace_id_idx ON public.vault USING btree (user_id, workspace_id);


--
-- Name: vault_workspace_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX vault_workspace_id_idx ON public.vault USING btree (workspace_id);


--
-- Name: verification_evidence_pipeline_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX verification_evidence_pipeline_idx ON public.verification_evidence USING btree (pipeline_id);


--
-- Name: verification_evidence_session_created_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX verification_evidence_session_created_idx ON public.verification_evidence USING btree (session_id, created_at);


--
-- Name: verification_evidence_session_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX verification_evidence_session_idx ON public.verification_evidence USING btree (session_id);


--
-- Name: workspace_invites_ws_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX workspace_invites_ws_idx ON public.workspace_invites USING btree (workspace_id);


--
-- Name: workspace_members_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX workspace_members_user_idx ON public.workspace_members USING btree (user_id);


--
-- Name: workspace_project_repos_default_uq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX workspace_project_repos_default_uq ON public.workspace_project_repos USING btree (workspace_id) WHERE is_default;


--
-- Name: workspace_repos_package_name_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX workspace_repos_package_name_idx ON public.workspace_repos USING btree (package_name);


--
-- Name: workspace_repos_user_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX workspace_repos_user_idx ON public.workspace_repos USING btree (user_id);


--
-- Name: workspace_repos_user_path_uidx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX workspace_repos_user_path_uidx ON public.workspace_repos USING btree (user_id, root_path);


--
-- Name: workspaces_one_default_per_user; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX workspaces_one_default_per_user ON public.workspaces USING btree (user_id) WHERE (is_default = true);


--
-- Name: workspaces_user_id_files_dir_uq; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX workspaces_user_id_files_dir_uq ON public.workspaces USING btree (user_id, files_dir);


--
-- Name: workspaces_user_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX workspaces_user_id_idx ON public.workspaces USING btree (user_id);


--
-- Name: companion_actions companion_action_event; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER companion_action_event AFTER UPDATE OF status ON public.companion_actions FOR EACH ROW EXECUTE FUNCTION public.companion_observe_execution();


--
-- Name: agents companion_agent_admission; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER companion_agent_admission BEFORE INSERT OR UPDATE OF status ON public.agents FOR EACH ROW EXECUTE FUNCTION public.companion_admit_execution();


--
-- Name: agents companion_agent_event; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER companion_agent_event AFTER UPDATE OF status ON public.agents FOR EACH ROW EXECUTE FUNCTION public.companion_observe_execution();


--
-- Name: companion_goals companion_goal_event; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER companion_goal_event AFTER INSERT ON public.companion_goals FOR EACH ROW EXECUTE FUNCTION public.companion_observe_goal();


--
-- Name: companion_goals companion_goal_state_event; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER companion_goal_state_event AFTER UPDATE OF state ON public.companion_goals FOR EACH ROW EXECUTE FUNCTION public.companion_observe_goal();


--
-- Name: pipelines companion_pipeline_admission; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER companion_pipeline_admission BEFORE INSERT OR UPDATE OF status ON public.pipelines FOR EACH ROW EXECUTE FUNCTION public.companion_admit_execution();


--
-- Name: pipelines companion_pipeline_event; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER companion_pipeline_event AFTER UPDATE ON public.pipelines FOR EACH ROW EXECUTE FUNCTION public.companion_observe_execution();


--
-- Name: sessions companion_session_event; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER companion_session_event AFTER UPDATE OF status ON public.sessions FOR EACH ROW EXECUTE FUNCTION public.companion_observe_execution();


--
-- Name: agent_events record_session_file_product; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER record_session_file_product AFTER INSERT ON public.agent_events FOR EACH ROW WHEN (((new.type = 'action'::text) AND ((new.data ->> 'type'::text) = 'file_change'::text) AND (jsonb_typeof((new.data -> 'path'::text)) = 'string'::text) AND (btrim((new.data ->> 'path'::text)) <> ''::text) AND (octet_length((new.data ->> 'path'::text)) <= 2000) AND (new.session_id ~ '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'::text))) EXECUTE FUNCTION public.record_session_file_product();


--
-- Name: sessions sessions_delete_tool_actions; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER sessions_delete_tool_actions AFTER DELETE ON public.sessions FOR EACH ROW EXECUTE FUNCTION public.delete_session_tool_actions();


--
-- Name: sessions sessions_keep_level; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER sessions_keep_level AFTER DELETE ON public.sessions FOR EACH ROW EXECUTE FUNCTION public.keep_deleted_session_level();


--
-- Name: sessions sessions_unsettle; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER sessions_unsettle BEFORE UPDATE OF message_count ON public.sessions FOR EACH ROW WHEN ((new.message_count > old.message_count)) EXECUTE FUNCTION public.unsettle_session();


--
-- Name: skills skill_topic_assignments_cleanup; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER skill_topic_assignments_cleanup AFTER DELETE ON public.skills FOR EACH ROW EXECUTE FUNCTION public.delete_skill_topic_assignments();


--
-- Name: space_change_calls space_change_calls_guard; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER space_change_calls_guard BEFORE UPDATE ON public.space_change_calls FOR EACH ROW EXECUTE FUNCTION public.space_change_call_guard();


--
-- Name: space_changes space_changes_guard; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER space_changes_guard BEFORE UPDATE ON public.space_changes FOR EACH ROW EXECUTE FUNCTION public.space_change_guard();


--
-- Name: users spend_budgets_personal_cleanup; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER spend_budgets_personal_cleanup BEFORE DELETE ON public.users FOR EACH ROW EXECUTE FUNCTION public.delete_personal_spend_budgets();


--
-- Name: task_state task_state_notify_trg; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER task_state_notify_trg AFTER INSERT OR UPDATE ON public.task_state FOR EACH ROW EXECUTE FUNCTION public.task_state_notify();


--
-- Name: hooks update_hooks_updated_at; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER update_hooks_updated_at BEFORE UPDATE ON public.hooks FOR EACH ROW EXECUTE FUNCTION public.update_updated_at_column();


--
-- Name: model_config update_model_config_updated_at; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER update_model_config_updated_at BEFORE UPDATE ON public.model_config FOR EACH ROW EXECUTE FUNCTION public.update_updated_at_column();


--
-- Name: pipeline_templates update_pipeline_templates_updated_at; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER update_pipeline_templates_updated_at BEFORE UPDATE ON public.pipeline_templates FOR EACH ROW EXECUTE FUNCTION public.update_updated_at_column();


--
-- Name: pipelines update_pipelines_updated_at; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER update_pipelines_updated_at BEFORE UPDATE ON public.pipelines FOR EACH ROW EXECUTE FUNCTION public.update_updated_at_column();


--
-- Name: sessions update_sessions_updated_at; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER update_sessions_updated_at BEFORE UPDATE ON public.sessions FOR EACH ROW EXECUTE FUNCTION public.update_updated_at_column();


--
-- Name: skill_permissions update_skill_permissions_updated_at; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER update_skill_permissions_updated_at BEFORE UPDATE ON public.skill_permissions FOR EACH ROW EXECUTE FUNCTION public.update_updated_at_column();


--
-- Name: users update_users_updated_at; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER update_users_updated_at BEFORE UPDATE ON public.users FOR EACH ROW EXECUTE FUNCTION public.update_updated_at_column();


--
-- Name: vault update_vault_updated_at; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER update_vault_updated_at BEFORE UPDATE ON public.vault FOR EACH ROW EXECUTE FUNCTION public.update_updated_at_column();


--
-- Name: users users_delete_tool_actions; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER users_delete_tool_actions AFTER DELETE ON public.users FOR EACH ROW EXECUTE FUNCTION public.delete_user_tool_actions();


--
-- Name: agent_approvals agent_approvals_resolved_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.agent_approvals
    ADD CONSTRAINT agent_approvals_resolved_by_fkey FOREIGN KEY (resolved_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: agent_approvals agent_approvals_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.agent_approvals
    ADD CONSTRAINT agent_approvals_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: agent_events agent_events_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.agent_events
    ADD CONSTRAINT agent_events_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: agents agents_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.agents
    ADD CONSTRAINT agents_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: api_tokens api_tokens_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.api_tokens
    ADD CONSTRAINT api_tokens_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: artifact_agent_refresh artifact_agent_refresh_artifact_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_agent_refresh
    ADD CONSTRAINT artifact_agent_refresh_artifact_id_fkey FOREIGN KEY (artifact_id) REFERENCES public.artifacts(id) ON DELETE CASCADE;


--
-- Name: artifact_agent_refresh artifact_agent_refresh_owner_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_agent_refresh
    ADD CONSTRAINT artifact_agent_refresh_owner_user_id_fkey FOREIGN KEY (owner_user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: artifact_data_snapshots artifact_data_snapshots_source_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_data_snapshots
    ADD CONSTRAINT artifact_data_snapshots_source_id_fkey FOREIGN KEY (source_id) REFERENCES public.artifact_data_sources(id) ON DELETE CASCADE;


--
-- Name: artifact_data_sources artifact_data_sources_artifact_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_data_sources
    ADD CONSTRAINT artifact_data_sources_artifact_id_fkey FOREIGN KEY (artifact_id) REFERENCES public.artifacts(id) ON DELETE CASCADE;


--
-- Name: artifact_exports artifact_exports_artifact_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_exports
    ADD CONSTRAINT artifact_exports_artifact_id_fkey FOREIGN KEY (artifact_id) REFERENCES public.artifacts(id) ON DELETE CASCADE;


--
-- Name: artifact_share_links artifact_share_links_artifact_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_share_links
    ADD CONSTRAINT artifact_share_links_artifact_id_fkey FOREIGN KEY (artifact_id) REFERENCES public.artifacts(id) ON DELETE CASCADE;


--
-- Name: artifact_share_links artifact_share_links_created_by_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_share_links
    ADD CONSTRAINT artifact_share_links_created_by_user_id_fkey FOREIGN KEY (created_by_user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: artifact_transforms artifact_transforms_artifact_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_transforms
    ADD CONSTRAINT artifact_transforms_artifact_id_fkey FOREIGN KEY (artifact_id) REFERENCES public.artifacts(id) ON DELETE CASCADE;


--
-- Name: artifact_versions artifact_versions_artifact_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_versions
    ADD CONSTRAINT artifact_versions_artifact_id_fkey FOREIGN KEY (artifact_id) REFERENCES public.artifacts(id) ON DELETE CASCADE;


--
-- Name: artifact_versions artifact_versions_created_by_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_versions
    ADD CONSTRAINT artifact_versions_created_by_user_id_fkey FOREIGN KEY (created_by_user_id) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: artifact_widgets artifact_widgets_artifact_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_widgets
    ADD CONSTRAINT artifact_widgets_artifact_id_fkey FOREIGN KEY (artifact_id) REFERENCES public.artifacts(id) ON DELETE CASCADE;


--
-- Name: artifacts artifacts_created_by_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifacts
    ADD CONSTRAINT artifacts_created_by_user_id_fkey FOREIGN KEY (created_by_user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: artifacts artifacts_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifacts
    ADD CONSTRAINT artifacts_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: background_jobs background_jobs_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.background_jobs
    ADD CONSTRAINT background_jobs_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: background_jobs background_jobs_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.background_jobs
    ADD CONSTRAINT background_jobs_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: calendar_feeds calendar_feeds_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.calendar_feeds
    ADD CONSTRAINT calendar_feeds_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: case_links case_links_case_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.case_links
    ADD CONSTRAINT case_links_case_id_fkey FOREIGN KEY (case_id) REFERENCES public.cases(id) ON DELETE CASCADE;


--
-- Name: case_links case_links_created_by_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.case_links
    ADD CONSTRAINT case_links_created_by_user_id_fkey FOREIGN KEY (created_by_user_id) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: cases cases_assignee_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.cases
    ADD CONSTRAINT cases_assignee_user_id_fkey FOREIGN KEY (assignee_user_id) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: cases cases_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.cases
    ADD CONSTRAINT cases_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: cases cases_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.cases
    ADD CONSTRAINT cases_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: channel_deliveries channel_deliveries_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.channel_deliveries
    ADD CONSTRAINT channel_deliveries_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: channel_identities channel_identities_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.channel_identities
    ADD CONSTRAINT channel_identities_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: channel_link_codes channel_link_codes_redeemed_by_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.channel_link_codes
    ADD CONSTRAINT channel_link_codes_redeemed_by_user_id_fkey FOREIGN KEY (redeemed_by_user_id) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: compaction_entries compaction_entries_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.compaction_entries
    ADD CONSTRAINT compaction_entries_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: companion_actions companion_actions_goal_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_actions
    ADD CONSTRAINT companion_actions_goal_id_fkey FOREIGN KEY (goal_id) REFERENCES public.companion_goals(id) ON DELETE CASCADE;


--
-- Name: companion_actions companion_actions_pipeline_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_actions
    ADD CONSTRAINT companion_actions_pipeline_id_fkey FOREIGN KEY (pipeline_id) REFERENCES public.pipelines(id) ON DELETE SET NULL;


--
-- Name: companion_actions companion_actions_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_actions
    ADD CONSTRAINT companion_actions_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: companion_activations companion_activations_goal_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_activations
    ADD CONSTRAINT companion_activations_goal_id_fkey FOREIGN KEY (goal_id) REFERENCES public.companion_goals(id) ON DELETE CASCADE;


--
-- Name: companion_activations companion_activations_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_activations
    ADD CONSTRAINT companion_activations_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: companion_claims companion_claims_action_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_claims
    ADD CONSTRAINT companion_claims_action_id_fkey FOREIGN KEY (action_id) REFERENCES public.companion_actions(id) ON DELETE CASCADE;


--
-- Name: companion_events companion_events_goal_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_events
    ADD CONSTRAINT companion_events_goal_id_fkey FOREIGN KEY (goal_id) REFERENCES public.companion_goals(id) ON DELETE CASCADE;


--
-- Name: companion_goals companion_goals_source_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_goals
    ADD CONSTRAINT companion_goals_source_session_id_fkey FOREIGN KEY (source_session_id) REFERENCES public.sessions(id) ON DELETE SET NULL;


--
-- Name: companion_goals companion_goals_task_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_goals
    ADD CONSTRAINT companion_goals_task_id_fkey FOREIGN KEY (task_id) REFERENCES public.tasks(id) ON DELETE SET NULL;


--
-- Name: companion_goals companion_goals_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_goals
    ADD CONSTRAINT companion_goals_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: companion_goals companion_goals_work_plan_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_goals
    ADD CONSTRAINT companion_goals_work_plan_session_id_fkey FOREIGN KEY (work_plan_session_id) REFERENCES public.sessions(id) ON DELETE SET NULL;


--
-- Name: companion_goals companion_goals_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_goals
    ADD CONSTRAINT companion_goals_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: companion_incidents companion_incidents_goal_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_incidents
    ADD CONSTRAINT companion_incidents_goal_id_fkey FOREIGN KEY (goal_id) REFERENCES public.companion_goals(id) ON DELETE CASCADE;


--
-- Name: companion_incidents companion_incidents_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_incidents
    ADD CONSTRAINT companion_incidents_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: companion_instructions companion_instructions_goal_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_instructions
    ADD CONSTRAINT companion_instructions_goal_id_fkey FOREIGN KEY (goal_id) REFERENCES public.companion_goals(id) ON DELETE CASCADE;


--
-- Name: companion_instructions companion_instructions_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_instructions
    ADD CONSTRAINT companion_instructions_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: companion_instructions companion_instructions_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_instructions
    ADD CONSTRAINT companion_instructions_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: companion_lookaround companion_lookaround_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_lookaround
    ADD CONSTRAINT companion_lookaround_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: companion_lookaround companion_lookaround_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_lookaround
    ADD CONSTRAINT companion_lookaround_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: companion_reports companion_reports_goal_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_reports
    ADD CONSTRAINT companion_reports_goal_id_fkey FOREIGN KEY (goal_id) REFERENCES public.companion_goals(id) ON DELETE CASCADE;


--
-- Name: companion_reports companion_reports_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_reports
    ADD CONSTRAINT companion_reports_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: companion_reports companion_reports_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_reports
    ADD CONSTRAINT companion_reports_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: companion_reports companion_reports_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_reports
    ADD CONSTRAINT companion_reports_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: companion_session_links companion_session_links_goal_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_session_links
    ADD CONSTRAINT companion_session_links_goal_id_fkey FOREIGN KEY (goal_id) REFERENCES public.companion_goals(id) ON DELETE CASCADE;


--
-- Name: companion_session_links companion_session_links_pipeline_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_session_links
    ADD CONSTRAINT companion_session_links_pipeline_id_fkey FOREIGN KEY (pipeline_id) REFERENCES public.pipelines(id) ON DELETE CASCADE;


--
-- Name: companion_session_links companion_session_links_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_session_links
    ADD CONSTRAINT companion_session_links_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: companion_settings companion_settings_supervisor_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_settings
    ADD CONSTRAINT companion_settings_supervisor_session_id_fkey FOREIGN KEY (supervisor_session_id) REFERENCES public.sessions(id) ON DELETE SET NULL;


--
-- Name: companion_settings companion_settings_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_settings
    ADD CONSTRAINT companion_settings_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: companion_settings companion_settings_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_settings
    ADD CONSTRAINT companion_settings_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: companion_stage_reservations companion_stage_reservations_goal_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_stage_reservations
    ADD CONSTRAINT companion_stage_reservations_goal_id_fkey FOREIGN KEY (goal_id) REFERENCES public.companion_goals(id) ON DELETE CASCADE;


--
-- Name: companion_stage_reservations companion_stage_reservations_pipeline_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_stage_reservations
    ADD CONSTRAINT companion_stage_reservations_pipeline_id_fkey FOREIGN KEY (pipeline_id) REFERENCES public.pipelines(id) ON DELETE CASCADE;


--
-- Name: companion_suggestions companion_suggestions_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_suggestions
    ADD CONSTRAINT companion_suggestions_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: companion_suggestions companion_suggestions_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_suggestions
    ADD CONSTRAINT companion_suggestions_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: companion_wakes companion_wakes_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_wakes
    ADD CONSTRAINT companion_wakes_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: companion_wakes companion_wakes_settings_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.companion_wakes
    ADD CONSTRAINT companion_wakes_settings_id_fkey FOREIGN KEY (settings_id) REFERENCES public.companion_settings(id) ON DELETE CASCADE;


--
-- Name: contacts contacts_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.contacts
    ADD CONSTRAINT contacts_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: contacts contacts_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.contacts
    ADD CONSTRAINT contacts_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: context_hooks context_hooks_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.context_hooks
    ADD CONSTRAINT context_hooks_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: context_turns context_turns_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.context_turns
    ADD CONSTRAINT context_turns_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: documents documents_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.documents
    ADD CONSTRAINT documents_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: email_channel_messages email_channel_messages_account_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.email_channel_messages
    ADD CONSTRAINT email_channel_messages_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.mail_accounts(id) ON DELETE CASCADE;


--
-- Name: email_channel_messages email_channel_messages_mail_message_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.email_channel_messages
    ADD CONSTRAINT email_channel_messages_mail_message_id_fkey FOREIGN KEY (mail_message_id) REFERENCES public.mail_messages(id) ON DELETE SET NULL;


--
-- Name: email_channel_messages email_channel_messages_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.email_channel_messages
    ADD CONSTRAINT email_channel_messages_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: email_handled email_handled_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.email_handled
    ADD CONSTRAINT email_handled_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: email_index_state email_index_state_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.email_index_state
    ADD CONSTRAINT email_index_state_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: email_index email_index_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.email_index
    ADD CONSTRAINT email_index_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: email_snoozes email_snoozes_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.email_snoozes
    ADD CONSTRAINT email_snoozes_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: email_triage_labels email_triage_labels_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.email_triage_labels
    ADD CONSTRAINT email_triage_labels_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: embeddings embeddings_doc_id_fk; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.embeddings
    ADD CONSTRAINT embeddings_doc_id_fk FOREIGN KEY (doc_id) REFERENCES public.documents(id) ON DELETE CASCADE;


--
-- Name: embeddings embeddings_parent_chunk_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.embeddings
    ADD CONSTRAINT embeddings_parent_chunk_id_fkey FOREIGN KEY (parent_chunk_id) REFERENCES public.embeddings(id) ON DELETE SET NULL;


--
-- Name: embeddings embeddings_repo_id_workspace_repos_id_fk; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.embeddings
    ADD CONSTRAINT embeddings_repo_id_workspace_repos_id_fk FOREIGN KEY (repo_id) REFERENCES public.workspace_repos(id) ON DELETE SET NULL;


--
-- Name: embeddings embeddings_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.embeddings
    ADD CONSTRAINT embeddings_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: federation_instances federation_instances_blocked_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.federation_instances
    ADD CONSTRAINT federation_instances_blocked_by_fkey FOREIGN KEY (blocked_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: file_leases file_leases_holder_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.file_leases
    ADD CONSTRAINT file_leases_holder_user_id_fkey FOREIGN KEY (holder_user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: file_leases file_leases_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.file_leases
    ADD CONSTRAINT file_leases_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: form_links form_links_created_by_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.form_links
    ADD CONSTRAINT form_links_created_by_user_id_fkey FOREIGN KEY (created_by_user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: form_links form_links_record_type_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.form_links
    ADD CONSTRAINT form_links_record_type_id_fkey FOREIGN KEY (record_type_id) REFERENCES public.record_types(id) ON DELETE CASCADE;


--
-- Name: group_channel_feedback group_channel_feedback_group_channel_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.group_channel_feedback
    ADD CONSTRAINT group_channel_feedback_group_channel_id_fkey FOREIGN KEY (group_channel_id) REFERENCES public.group_channels(id) ON DELETE CASCADE;


--
-- Name: group_channel_feedback group_channel_feedback_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.group_channel_feedback
    ADD CONSTRAINT group_channel_feedback_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: group_channel_rooms group_channel_rooms_group_channel_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.group_channel_rooms
    ADD CONSTRAINT group_channel_rooms_group_channel_id_fkey FOREIGN KEY (group_channel_id) REFERENCES public.group_channels(id) ON DELETE CASCADE;


--
-- Name: group_channel_rooms group_channel_rooms_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.group_channel_rooms
    ADD CONSTRAINT group_channel_rooms_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: group_channels group_channels_owner_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.group_channels
    ADD CONSTRAINT group_channels_owner_user_id_fkey FOREIGN KEY (owner_user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: group_channels group_channels_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.group_channels
    ADD CONSTRAINT group_channels_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: heartbeat_checks heartbeat_checks_hook_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.heartbeat_checks
    ADD CONSTRAINT heartbeat_checks_hook_id_fkey FOREIGN KEY (hook_id) REFERENCES public.hooks(id) ON DELETE CASCADE;


--
-- Name: hook_executions hook_executions_hook_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.hook_executions
    ADD CONSTRAINT hook_executions_hook_id_fkey FOREIGN KEY (hook_id) REFERENCES public.hooks(id) ON DELETE CASCADE;


--
-- Name: hook_executions hook_executions_recurring_task_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.hook_executions
    ADD CONSTRAINT hook_executions_recurring_task_id_fkey FOREIGN KEY (recurring_task_id) REFERENCES public.recurring_tasks(id) ON DELETE CASCADE;


--
-- Name: hook_thread_sessions hook_thread_sessions_hook_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.hook_thread_sessions
    ADD CONSTRAINT hook_thread_sessions_hook_id_fkey FOREIGN KEY (hook_id) REFERENCES public.hooks(id) ON DELETE CASCADE;


--
-- Name: hooks hooks_session_id_sessions_id_fk; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.hooks
    ADD CONSTRAINT hooks_session_id_sessions_id_fk FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE SET NULL;


--
-- Name: hooks hooks_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.hooks
    ADD CONSTRAINT hooks_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);


--
-- Name: hooks hooks_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.hooks
    ADD CONSTRAINT hooks_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: impersonation_sessions impersonation_sessions_actor_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.impersonation_sessions
    ADD CONSTRAINT impersonation_sessions_actor_user_id_fkey FOREIGN KEY (actor_user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: impersonation_sessions impersonation_sessions_target_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.impersonation_sessions
    ADD CONSTRAINT impersonation_sessions_target_user_id_fkey FOREIGN KEY (target_user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: index_backlog index_backlog_owner_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.index_backlog
    ADD CONSTRAINT index_backlog_owner_user_id_fkey FOREIGN KEY (owner_user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: inline_ui_blocks inline_ui_blocks_requester_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inline_ui_blocks
    ADD CONSTRAINT inline_ui_blocks_requester_id_fkey FOREIGN KEY (requester_id) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: inline_ui_blocks inline_ui_blocks_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inline_ui_blocks
    ADD CONSTRAINT inline_ui_blocks_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: knowledge_links knowledge_links_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.knowledge_links
    ADD CONSTRAINT knowledge_links_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: mail_accounts mail_accounts_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.mail_accounts
    ADD CONSTRAINT mail_accounts_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: mail_accounts mail_accounts_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.mail_accounts
    ADD CONSTRAINT mail_accounts_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: mail_messages mail_messages_account_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.mail_messages
    ADD CONSTRAINT mail_messages_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.mail_accounts(id) ON DELETE CASCADE;


--
-- Name: mail_messages mail_messages_author_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.mail_messages
    ADD CONSTRAINT mail_messages_author_id_fkey FOREIGN KEY (author_id) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: mail_messages mail_messages_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.mail_messages
    ADD CONSTRAINT mail_messages_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: mail_messages mail_messages_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.mail_messages
    ADD CONSTRAINT mail_messages_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: mail_raw mail_raw_message_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.mail_raw
    ADD CONSTRAINT mail_raw_message_id_fkey FOREIGN KEY (message_id) REFERENCES public.mail_messages(id) ON DELETE CASCADE;


--
-- Name: memories memories_superseded_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.memories
    ADD CONSTRAINT memories_superseded_by_fkey FOREIGN KEY (superseded_by) REFERENCES public.memories(id) ON DELETE SET NULL;


--
-- Name: memories memories_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.memories
    ADD CONSTRAINT memories_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: memories memories_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.memories
    ADD CONSTRAINT memories_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: messages messages_author_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.messages
    ADD CONSTRAINT messages_author_user_id_fkey FOREIGN KEY (author_user_id) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: messages messages_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.messages
    ADD CONSTRAINT messages_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: model_config model_config_org_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_config
    ADD CONSTRAINT model_config_org_id_fkey FOREIGN KEY (org_id) REFERENCES public.organizations(id) ON DELETE CASCADE;


--
-- Name: model_config model_config_owner_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_config
    ADD CONSTRAINT model_config_owner_user_id_fkey FOREIGN KEY (owner_user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: monitors monitors_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.monitors
    ADD CONSTRAINT monitors_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: monitors monitors_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.monitors
    ADD CONSTRAINT monitors_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: note_edit_proposals note_edit_proposals_decided_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.note_edit_proposals
    ADD CONSTRAINT note_edit_proposals_decided_by_fkey FOREIGN KEY (decided_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: note_edit_proposals note_edit_proposals_note_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.note_edit_proposals
    ADD CONSTRAINT note_edit_proposals_note_id_fkey FOREIGN KEY (note_id) REFERENCES public.notes(id) ON DELETE CASCADE;


--
-- Name: note_edit_proposals note_edit_proposals_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.note_edit_proposals
    ADD CONSTRAINT note_edit_proposals_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: note_edit_proposals note_edit_proposals_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.note_edit_proposals
    ADD CONSTRAINT note_edit_proposals_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: note_revisions note_revisions_note_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.note_revisions
    ADD CONSTRAINT note_revisions_note_id_fkey FOREIGN KEY (note_id) REFERENCES public.notes(id) ON DELETE CASCADE;


--
-- Name: note_revisions note_revisions_on_behalf_of_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.note_revisions
    ADD CONSTRAINT note_revisions_on_behalf_of_user_id_fkey FOREIGN KEY (on_behalf_of_user_id) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: note_revisions note_revisions_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.note_revisions
    ADD CONSTRAINT note_revisions_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: notes notes_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.notes
    ADD CONSTRAINT notes_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: notification_destinations notification_destinations_created_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.notification_destinations
    ADD CONSTRAINT notification_destinations_created_by_fkey FOREIGN KEY (created_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: notification_destinations notification_destinations_org_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.notification_destinations
    ADD CONSTRAINT notification_destinations_org_id_fkey FOREIGN KEY (org_id) REFERENCES public.organizations(id) ON DELETE CASCADE;


--
-- Name: notifications notifications_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.notifications
    ADD CONSTRAINT notifications_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);


--
-- Name: notifications notifications_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.notifications
    ADD CONSTRAINT notifications_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: org_members org_members_org_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.org_members
    ADD CONSTRAINT org_members_org_id_fkey FOREIGN KEY (org_id) REFERENCES public.organizations(id) ON DELETE CASCADE;


--
-- Name: org_members org_members_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.org_members
    ADD CONSTRAINT org_members_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: org_sso_config org_sso_config_org_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.org_sso_config
    ADD CONSTRAINT org_sso_config_org_id_fkey FOREIGN KEY (org_id) REFERENCES public.organizations(id) ON DELETE CASCADE;


--
-- Name: organizations organizations_created_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.organizations
    ADD CONSTRAINT organizations_created_by_fkey FOREIGN KEY (created_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: permission_requests permission_requests_resolved_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.permission_requests
    ADD CONSTRAINT permission_requests_resolved_by_fkey FOREIGN KEY (resolved_by) REFERENCES public.users(id);


--
-- Name: permission_requests permission_requests_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.permission_requests
    ADD CONSTRAINT permission_requests_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);


--
-- Name: pipeline_checkpoints pipeline_checkpoints_pipeline_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.pipeline_checkpoints
    ADD CONSTRAINT pipeline_checkpoints_pipeline_id_fkey FOREIGN KEY (pipeline_id) REFERENCES public.pipelines(id) ON DELETE CASCADE;


--
-- Name: pipeline_edges pipeline_edges_pipeline_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.pipeline_edges
    ADD CONSTRAINT pipeline_edges_pipeline_id_fkey FOREIGN KEY (pipeline_id) REFERENCES public.pipelines(id) ON DELETE CASCADE;


--
-- Name: pipeline_nodes pipeline_stages_approved_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.pipeline_nodes
    ADD CONSTRAINT pipeline_stages_approved_by_fkey FOREIGN KEY (approved_by) REFERENCES public.users(id);


--
-- Name: pipeline_nodes pipeline_stages_pipeline_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.pipeline_nodes
    ADD CONSTRAINT pipeline_stages_pipeline_id_fkey FOREIGN KEY (pipeline_id) REFERENCES public.pipelines(id) ON DELETE CASCADE;


--
-- Name: pipeline_templates pipeline_templates_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.pipeline_templates
    ADD CONSTRAINT pipeline_templates_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);


--
-- Name: pipelines pipelines_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.pipelines
    ADD CONSTRAINT pipelines_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id);


--
-- Name: pipelines pipelines_session_id_sessions_id_fk; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.pipelines
    ADD CONSTRAINT pipelines_session_id_sessions_id_fk FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: pipelines pipelines_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.pipelines
    ADD CONSTRAINT pipelines_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);


--
-- Name: pipelines pipelines_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.pipelines
    ADD CONSTRAINT pipelines_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: plan_items plan_items_created_by_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plan_items
    ADD CONSTRAINT plan_items_created_by_user_id_fkey FOREIGN KEY (created_by_user_id) REFERENCES public.users(id);


--
-- Name: plan_items plan_items_pipeline_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plan_items
    ADD CONSTRAINT plan_items_pipeline_id_fkey FOREIGN KEY (pipeline_id) REFERENCES public.pipelines(id) ON DELETE CASCADE;


--
-- Name: plugin_items plugin_items_package_name_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_items
    ADD CONSTRAINT plugin_items_package_name_fkey FOREIGN KEY (package_name) REFERENCES public.plugin_packages(name) ON DELETE CASCADE;


--
-- Name: plugin_items plugin_items_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_items
    ADD CONSTRAINT plugin_items_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: plugin_packages plugin_packages_in_process_approved_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_packages
    ADD CONSTRAINT plugin_packages_in_process_approved_by_fkey FOREIGN KEY (in_process_approved_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: plugin_packages plugin_packages_installed_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_packages
    ADD CONSTRAINT plugin_packages_installed_by_fkey FOREIGN KEY (installed_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: plugin_revocations plugin_revocations_cleared_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_revocations
    ADD CONSTRAINT plugin_revocations_cleared_by_fkey FOREIGN KEY (cleared_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: plugin_store plugin_store_package_name_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_store
    ADD CONSTRAINT plugin_store_package_name_fkey FOREIGN KEY (package_name) REFERENCES public.plugin_packages(name) ON DELETE CASCADE;


--
-- Name: plugin_store_usage plugin_store_usage_package_name_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_store_usage
    ADD CONSTRAINT plugin_store_usage_package_name_fkey FOREIGN KEY (package_name) REFERENCES public.plugin_packages(name) ON DELETE CASCADE;


--
-- Name: plugin_store_usage plugin_store_usage_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_store_usage
    ADD CONSTRAINT plugin_store_usage_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: plugin_store_usage plugin_store_usage_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_store_usage
    ADD CONSTRAINT plugin_store_usage_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: plugin_store plugin_store_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_store
    ADD CONSTRAINT plugin_store_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: plugin_store plugin_store_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.plugin_store
    ADD CONSTRAINT plugin_store_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: push_tokens push_tokens_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.push_tokens
    ADD CONSTRAINT push_tokens_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: record_types record_types_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.record_types
    ADD CONSTRAINT record_types_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: record_types record_types_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.record_types
    ADD CONSTRAINT record_types_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: records records_type_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.records
    ADD CONSTRAINT records_type_id_fkey FOREIGN KEY (type_id) REFERENCES public.record_types(id) ON DELETE RESTRICT;


--
-- Name: records records_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.records
    ADD CONSTRAINT records_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: records records_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.records
    ADD CONSTRAINT records_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: recurring_tasks recurring_tasks_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.recurring_tasks
    ADD CONSTRAINT recurring_tasks_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);


--
-- Name: remote_spaces remote_spaces_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.remote_spaces
    ADD CONSTRAINT remote_spaces_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: room_feedback room_feedback_message_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.room_feedback
    ADD CONSTRAINT room_feedback_message_id_fkey FOREIGN KEY (message_id) REFERENCES public.messages(id) ON DELETE CASCADE;


--
-- Name: room_feedback room_feedback_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.room_feedback
    ADD CONSTRAINT room_feedback_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: room_feedback room_feedback_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.room_feedback
    ADD CONSTRAINT room_feedback_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: room_members room_members_added_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.room_members
    ADD CONSTRAINT room_members_added_by_fkey FOREIGN KEY (added_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: room_members room_members_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.room_members
    ADD CONSTRAINT room_members_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: room_members room_members_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.room_members
    ADD CONSTRAINT room_members_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: room_modes room_modes_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.room_modes
    ADD CONSTRAINT room_modes_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: room_modes room_modes_updated_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.room_modes
    ADD CONSTRAINT room_modes_updated_by_fkey FOREIGN KEY (updated_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: room_reads room_reads_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.room_reads
    ADD CONSTRAINT room_reads_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: room_reads room_reads_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.room_reads
    ADD CONSTRAINT room_reads_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: scan_folder_files scan_folder_files_folder_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.scan_folder_files
    ADD CONSTRAINT scan_folder_files_folder_id_fkey FOREIGN KEY (folder_id) REFERENCES public.scan_folders(id) ON DELETE CASCADE;


--
-- Name: scan_folders scan_folders_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.scan_folders
    ADD CONSTRAINT scan_folders_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: scan_folders scan_folders_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.scan_folders
    ADD CONSTRAINT scan_folders_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: self_changes self_changes_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.self_changes
    ADD CONSTRAINT self_changes_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: self_changes self_changes_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.self_changes
    ADD CONSTRAINT self_changes_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: session_file_products session_file_products_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_file_products
    ADD CONSTRAINT session_file_products_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: session_followups session_followups_owner_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_followups
    ADD CONSTRAINT session_followups_owner_id_fkey FOREIGN KEY (owner_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: session_followups session_followups_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_followups
    ADD CONSTRAINT session_followups_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: session_guest_links session_guest_links_created_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_guest_links
    ADD CONSTRAINT session_guest_links_created_by_fkey FOREIGN KEY (created_by) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: session_guest_links session_guest_links_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_guest_links
    ADD CONSTRAINT session_guest_links_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: session_guest_messages session_guest_messages_link_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_guest_messages
    ADD CONSTRAINT session_guest_messages_link_id_fkey FOREIGN KEY (link_id) REFERENCES public.session_guest_links(id) ON DELETE CASCADE;


--
-- Name: session_guest_messages session_guest_messages_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_guest_messages
    ADD CONSTRAINT session_guest_messages_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: session_instructions session_instructions_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_instructions
    ADD CONSTRAINT session_instructions_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: session_pull_requests session_pull_requests_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_pull_requests
    ADD CONSTRAINT session_pull_requests_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: session_settle_log session_settle_log_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_settle_log
    ADD CONSTRAINT session_settle_log_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;


--
-- Name: sessions sessions_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.sessions
    ADD CONSTRAINT sessions_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);


--
-- Name: sessions sessions_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.sessions
    ADD CONSTRAINT sessions_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: skill_permissions skill_permissions_granted_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skill_permissions
    ADD CONSTRAINT skill_permissions_granted_by_fkey FOREIGN KEY (granted_by) REFERENCES public.users(id);


--
-- Name: skill_permissions skill_permissions_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skill_permissions
    ADD CONSTRAINT skill_permissions_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);


--
-- Name: skill_proposals skill_proposals_merged_into_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skill_proposals
    ADD CONSTRAINT skill_proposals_merged_into_id_fkey FOREIGN KEY (merged_into_id) REFERENCES public.skill_proposals(id) ON DELETE SET NULL;


--
-- Name: skill_proposals skill_proposals_promoted_skill_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skill_proposals
    ADD CONSTRAINT skill_proposals_promoted_skill_id_fkey FOREIGN KEY (promoted_skill_id) REFERENCES public.skills(id) ON DELETE SET NULL;


--
-- Name: skill_proposals skill_proposals_target_skill_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skill_proposals
    ADD CONSTRAINT skill_proposals_target_skill_id_fkey FOREIGN KEY (target_skill_id) REFERENCES public.skills(id) ON DELETE CASCADE;


--
-- Name: skill_proposals skill_proposals_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skill_proposals
    ADD CONSTRAINT skill_proposals_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: skill_selections skill_selections_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skill_selections
    ADD CONSTRAINT skill_selections_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: skills skills_org_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skills
    ADD CONSTRAINT skills_org_id_fkey FOREIGN KEY (org_id) REFERENCES public.organizations(id) ON DELETE CASCADE;


--
-- Name: skills skills_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skills
    ADD CONSTRAINT skills_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: skills skills_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.skills
    ADD CONSTRAINT skills_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: space_change_calls space_change_calls_change_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_change_calls
    ADD CONSTRAINT space_change_calls_change_id_fkey FOREIGN KEY (change_id) REFERENCES public.space_changes(id) ON DELETE CASCADE;


--
-- Name: space_change_calls space_change_calls_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_change_calls
    ADD CONSTRAINT space_change_calls_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: space_changes space_changes_decided_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_changes
    ADD CONSTRAINT space_changes_decided_by_fkey FOREIGN KEY (decided_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: space_changes space_changes_requester_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_changes
    ADD CONSTRAINT space_changes_requester_id_fkey FOREIGN KEY (requester_id) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: space_changes space_changes_resolved_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_changes
    ADD CONSTRAINT space_changes_resolved_by_fkey FOREIGN KEY (resolved_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: space_changes space_changes_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_changes
    ADD CONSTRAINT space_changes_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: space_connection_tools space_connection_tools_connection_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_connection_tools
    ADD CONSTRAINT space_connection_tools_connection_id_fkey FOREIGN KEY (connection_id) REFERENCES public.space_connections(id) ON DELETE CASCADE;


--
-- Name: space_connection_tools space_connection_tools_released_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_connection_tools
    ADD CONSTRAINT space_connection_tools_released_by_fkey FOREIGN KEY (released_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: space_connection_tools space_connection_tools_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_connection_tools
    ADD CONSTRAINT space_connection_tools_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: space_connections space_connections_set_up_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_connections
    ADD CONSTRAINT space_connections_set_up_by_fkey FOREIGN KEY (set_up_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: space_connections space_connections_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_connections
    ADD CONSTRAINT space_connections_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: space_member_notices space_member_notices_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_member_notices
    ADD CONSTRAINT space_member_notices_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: space_member_notices space_member_notices_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_member_notices
    ADD CONSTRAINT space_member_notices_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: space_memory space_memory_author_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_memory
    ADD CONSTRAINT space_memory_author_user_id_fkey FOREIGN KEY (author_user_id) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: space_memory space_memory_retracted_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_memory
    ADD CONSTRAINT space_memory_retracted_by_fkey FOREIGN KEY (retracted_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: space_memory space_memory_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.space_memory
    ADD CONSTRAINT space_memory_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE RESTRICT;


--
-- Name: spend_budgets spend_budgets_user_id_users_id_fk; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.spend_budgets
    ADD CONSTRAINT spend_budgets_user_id_users_id_fk FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: swarm_nodes swarm_nodes_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.swarm_nodes
    ADD CONSTRAINT swarm_nodes_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: task_comments task_comments_task_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_comments
    ADD CONSTRAINT task_comments_task_id_fkey FOREIGN KEY (task_id) REFERENCES public.tasks(id) ON DELETE CASCADE;


--
-- Name: task_comments task_comments_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_comments
    ADD CONSTRAINT task_comments_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: task_lists task_lists_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_lists
    ADD CONSTRAINT task_lists_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: task_lists task_lists_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_lists
    ADD CONSTRAINT task_lists_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: task_note_links task_note_links_created_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_note_links
    ADD CONSTRAINT task_note_links_created_by_fkey FOREIGN KEY (created_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: task_note_links task_note_links_note_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_note_links
    ADD CONSTRAINT task_note_links_note_id_fkey FOREIGN KEY (note_id) REFERENCES public.notes(id) ON DELETE CASCADE;


--
-- Name: task_note_links task_note_links_task_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_note_links
    ADD CONSTRAINT task_note_links_task_id_fkey FOREIGN KEY (task_id) REFERENCES public.tasks(id) ON DELETE CASCADE;


--
-- Name: task_state task_state_swarm_node_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_state
    ADD CONSTRAINT task_state_swarm_node_id_fkey FOREIGN KEY (swarm_node_id) REFERENCES public.swarm_nodes(id) ON DELETE SET NULL;


--
-- Name: task_state task_state_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_state
    ADD CONSTRAINT task_state_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: task_state task_state_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_state
    ADD CONSTRAINT task_state_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: task_user_state task_user_state_task_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_user_state
    ADD CONSTRAINT task_user_state_task_id_fkey FOREIGN KEY (task_id) REFERENCES public.tasks(id) ON DELETE CASCADE;


--
-- Name: task_user_state task_user_state_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.task_user_state
    ADD CONSTRAINT task_user_state_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: tasks tasks_parent_id_tasks_id_fk; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.tasks
    ADD CONSTRAINT tasks_parent_id_tasks_id_fk FOREIGN KEY (parent_id) REFERENCES public.tasks(id) ON DELETE SET NULL;


--
-- Name: tasks tasks_user_id_users_id_fk; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.tasks
    ADD CONSTRAINT tasks_user_id_users_id_fk FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: tasks tasks_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.tasks
    ADD CONSTRAINT tasks_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: trajectory_runs trajectory_runs_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.trajectory_runs
    ADD CONSTRAINT trajectory_runs_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: user_model_bindings user_model_bindings_model_name_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.user_model_bindings
    ADD CONSTRAINT user_model_bindings_model_name_fkey FOREIGN KEY (model_name) REFERENCES public.model_config(name) ON UPDATE CASCADE ON DELETE CASCADE;


--
-- Name: user_model_bindings user_model_bindings_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.user_model_bindings
    ADD CONSTRAINT user_model_bindings_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: user_quotas user_quotas_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.user_quotas
    ADD CONSTRAINT user_quotas_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: vault vault_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vault
    ADD CONSTRAINT vault_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: workspace_invites workspace_invites_created_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_invites
    ADD CONSTRAINT workspace_invites_created_by_fkey FOREIGN KEY (created_by) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: workspace_invites workspace_invites_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_invites
    ADD CONSTRAINT workspace_invites_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: workspace_members workspace_members_invited_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_members
    ADD CONSTRAINT workspace_members_invited_by_fkey FOREIGN KEY (invited_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: workspace_members workspace_members_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_members
    ADD CONSTRAINT workspace_members_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: workspace_members workspace_members_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_members
    ADD CONSTRAINT workspace_members_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: workspace_models workspace_models_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_models
    ADD CONSTRAINT workspace_models_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: workspace_project_repos workspace_project_repos_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_project_repos
    ADD CONSTRAINT workspace_project_repos_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: workspace_projects workspace_projects_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_projects
    ADD CONSTRAINT workspace_projects_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: workspace_repos workspace_repos_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_repos
    ADD CONSTRAINT workspace_repos_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE SET NULL;


--
-- Name: workspace_settle_actions workspace_settle_actions_workspace_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspace_settle_actions
    ADD CONSTRAINT workspace_settle_actions_workspace_id_fkey FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id) ON DELETE CASCADE;


--
-- Name: workspaces workspaces_created_by_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspaces
    ADD CONSTRAINT workspaces_created_by_fkey FOREIGN KEY (created_by) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: workspaces workspaces_sponsor_user_id_fk; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspaces
    ADD CONSTRAINT workspaces_sponsor_user_id_fk FOREIGN KEY (sponsor_user_id) REFERENCES public.users(id) ON DELETE SET NULL;


--
-- Name: workspaces workspaces_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workspaces
    ADD CONSTRAINT workspaces_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;


--
-- Name: agent_events; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.agent_events ENABLE ROW LEVEL SECURITY;

--
-- Name: agent_events agent_events_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY agent_events_owner_policy ON public.agent_events USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (user_id = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (user_id = current_setting('app.current_user_id'::text, true))));


--
-- Name: agents; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.agents ENABLE ROW LEVEL SECURITY;

--
-- Name: agents agents_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY agents_owner_policy ON public.agents USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (user_id = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (user_id = current_setting('app.current_user_id'::text, true))));


--
-- Name: api_tokens; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.api_tokens ENABLE ROW LEVEL SECURITY;

--
-- Name: api_tokens api_tokens_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY api_tokens_owner_policy ON public.api_tokens USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- Name: channel_identities; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.channel_identities ENABLE ROW LEVEL SECURITY;

--
-- Name: channel_identities channel_identities_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY channel_identities_owner_policy ON public.channel_identities USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- Name: documents; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.documents ENABLE ROW LEVEL SECURITY;

--
-- Name: documents documents_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY documents_owner_policy ON public.documents USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (user_id = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (user_id = current_setting('app.current_user_id'::text, true))));


--
-- Name: embeddings; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.embeddings ENABLE ROW LEVEL SECURITY;

--
-- Name: embeddings embeddings_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY embeddings_owner_policy ON public.embeddings USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- Name: hook_executions; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.hook_executions ENABLE ROW LEVEL SECURITY;

--
-- Name: hook_executions hook_executions_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY hook_executions_owner_policy ON public.hook_executions USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- Name: hooks; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.hooks ENABLE ROW LEVEL SECURITY;

--
-- Name: hooks hooks_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY hooks_owner_policy ON public.hooks USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- Name: impersonation_sessions; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.impersonation_sessions ENABLE ROW LEVEL SECURITY;

--
-- Name: impersonation_sessions impersonation_sessions_party_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY impersonation_sessions_party_policy ON public.impersonation_sessions USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((actor_user_id)::text = current_setting('app.current_user_id'::text, true)) OR ((target_user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((actor_user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- Name: messages; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.messages ENABLE ROW LEVEL SECURITY;

--
-- Name: messages messages_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY messages_owner_policy ON public.messages USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (EXISTS ( SELECT 1
   FROM public.sessions
  WHERE ((sessions.id = messages.session_id) AND ((sessions.user_id)::text = current_setting('app.current_user_id'::text, true))))))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (EXISTS ( SELECT 1
   FROM public.sessions
  WHERE ((sessions.id = messages.session_id) AND ((sessions.user_id)::text = current_setting('app.current_user_id'::text, true)))))));


--
-- Name: notifications; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.notifications ENABLE ROW LEVEL SECURITY;

--
-- Name: notifications notifications_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY notifications_owner_policy ON public.notifications USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- Name: org_members; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.org_members ENABLE ROW LEVEL SECURITY;

--
-- Name: org_members org_members_self_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY org_members_self_policy ON public.org_members USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- Name: organizations; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.organizations ENABLE ROW LEVEL SECURITY;

--
-- Name: organizations organizations_member_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY organizations_member_policy ON public.organizations USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (EXISTS ( SELECT 1
   FROM public.org_members
  WHERE ((org_members.org_id = organizations.id) AND ((org_members.user_id)::text = current_setting('app.current_user_id'::text, true))))))) WITH CHECK ((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text));


--
-- Name: permission_requests; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.permission_requests ENABLE ROW LEVEL SECURITY;

--
-- Name: permission_requests permission_requests_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY permission_requests_owner_policy ON public.permission_requests USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- Name: pipeline_edges; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.pipeline_edges ENABLE ROW LEVEL SECURITY;

--
-- Name: pipeline_edges pipeline_edges_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY pipeline_edges_owner_policy ON public.pipeline_edges USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (EXISTS ( SELECT 1
   FROM public.pipelines
  WHERE ((pipelines.id = pipeline_edges.pipeline_id) AND ((pipelines.user_id)::text = current_setting('app.current_user_id'::text, true))))))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (EXISTS ( SELECT 1
   FROM public.pipelines
  WHERE ((pipelines.id = pipeline_edges.pipeline_id) AND ((pipelines.user_id)::text = current_setting('app.current_user_id'::text, true)))))));


--
-- Name: pipeline_nodes; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.pipeline_nodes ENABLE ROW LEVEL SECURITY;

--
-- Name: pipeline_nodes pipeline_nodes_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY pipeline_nodes_owner_policy ON public.pipeline_nodes USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (EXISTS ( SELECT 1
   FROM public.pipelines
  WHERE ((pipelines.id = pipeline_nodes.pipeline_id) AND ((pipelines.user_id)::text = current_setting('app.current_user_id'::text, true))))))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (EXISTS ( SELECT 1
   FROM public.pipelines
  WHERE ((pipelines.id = pipeline_nodes.pipeline_id) AND ((pipelines.user_id)::text = current_setting('app.current_user_id'::text, true)))))));


--
-- Name: pipelines; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.pipelines ENABLE ROW LEVEL SECURITY;

--
-- Name: pipelines pipelines_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY pipelines_owner_policy ON public.pipelines USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- Name: plan_items; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.plan_items ENABLE ROW LEVEL SECURITY;

--
-- Name: plan_items plan_items_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY plan_items_owner_policy ON public.plan_items USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (EXISTS ( SELECT 1
   FROM public.pipelines
  WHERE ((pipelines.id = plan_items.pipeline_id) AND ((pipelines.user_id)::text = current_setting('app.current_user_id'::text, true))))))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (EXISTS ( SELECT 1
   FROM public.pipelines
  WHERE ((pipelines.id = plan_items.pipeline_id) AND ((pipelines.user_id)::text = current_setting('app.current_user_id'::text, true)))))));


--
-- Name: recurring_tasks; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.recurring_tasks ENABLE ROW LEVEL SECURITY;

--
-- Name: recurring_tasks recurring_tasks_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY recurring_tasks_owner_policy ON public.recurring_tasks USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- Name: sessions; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.sessions ENABLE ROW LEVEL SECURITY;

--
-- Name: sessions sessions_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY sessions_owner_policy ON public.sessions USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- Name: skill_permissions; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.skill_permissions ENABLE ROW LEVEL SECURITY;

--
-- Name: skill_permissions skill_permissions_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY skill_permissions_owner_policy ON public.skill_permissions USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- Name: swarm_nodes; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.swarm_nodes ENABLE ROW LEVEL SECURITY;

--
-- Name: swarm_nodes swarm_nodes_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY swarm_nodes_owner_policy ON public.swarm_nodes USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (user_id = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (user_id = current_setting('app.current_user_id'::text, true))));


--
-- Name: trajectory_runs; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.trajectory_runs ENABLE ROW LEVEL SECURITY;

--
-- Name: trajectory_runs trajectory_runs_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY trajectory_runs_owner_policy ON public.trajectory_runs USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- Name: user_quotas; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.user_quotas ENABLE ROW LEVEL SECURITY;

--
-- Name: user_quotas user_quotas_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY user_quotas_owner_policy ON public.user_quotas USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- Name: vault; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.vault ENABLE ROW LEVEL SECURITY;

--
-- Name: vault vault_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY vault_owner_policy ON public.vault USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (user_id = current_setting('app.current_user_id'::text, true)) OR (scope = 'system'::public.vault_scope))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR (user_id = current_setting('app.current_user_id'::text, true))));


--
-- Name: workspaces; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.workspaces ENABLE ROW LEVEL SECURITY;

--
-- Name: workspaces workspaces_owner_policy; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY workspaces_owner_policy ON public.workspaces USING (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true)))) WITH CHECK (((COALESCE(current_setting('app.bypass_rls'::text, true), 'true'::text) = 'true'::text) OR ((user_id)::text = current_setting('app.current_user_id'::text, true))));


--
-- PostgreSQL database dump complete
--
