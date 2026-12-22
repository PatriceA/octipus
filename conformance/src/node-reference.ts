import { resolve } from 'node:path';

/**
 * Root of the frozen Node reference: a detached worktree of the last commit with the Node backend, made by
 * scripts/node-reference.sh (lane-setup.sh runs it). Every Node start and Node source path resolves from here,
 * never from the product tree. Static imports use the default location; the script links it to an override.
 */
export const NODE_REF = resolve(process.env.OCTIPUS_NODE_REFERENCE ?? resolve(import.meta.dirname, '../node-reference'));
