/**
 * Node side of the skill snapshot parity test (src/routes/skill_registry.rs,
 * `node_loader_parity`): runs src/skills/external-loader.ts on a fixture tree
 * and prints every mounted skill without its load-time timestamps.
 *
 *   tsx skills_snapshot_peer.ts <cwd> <home> <configuredDirs JSON>
 */
import { loadExternalSkills } from '../../../../src/skills/external-loader.ts';

const [cwd, home, dirs] = process.argv.slice(2);
const skills = loadExternalSkills({ cwd, home, configuredDirs: JSON.parse(dirs ?? '[]') as string[], enabled: true });
console.log(JSON.stringify(skills.map(s => ({
  id: s.id, name: s.name, category: s.category, description: s.description, content: s.content,
  principles: s.principles, bestPractices: s.bestPractices, antiPatterns: s.antiPatterns,
  frameworks: s.frameworks, sources: s.sources,
}))));
