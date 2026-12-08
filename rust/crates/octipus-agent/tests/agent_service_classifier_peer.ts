/**
 * Node side of `the_classifier_matches_node_on_a_corpus` in
 * tests/agent_service.rs: runs each message through `classifyMessage`
 * (src/core/agent/classifier.ts) and prints one JSON array of
 * `{ message, node }`, recorded as tests/agent_service_classifier.json with
 * `RECORD_CLASSIFIER_FIXTURE=1`.
 *
 * Deleted with src/ in phase 6 (the recorded answers stay).
 */
import { classifyMessage } from '@/core/agent/classifier';

const corpus = [
  // the recorded conformance turns
  'Reply with just the word "ok".', 'Hello, this is an E2E test.', 'Follow-up: say ok.',
  'Side question: what is two plus two?', 'Keep going.', 'Start the work.',
  // approvals and casual
  'yes', 'No, cancel that', 'go ahead', 'LGTM', "don't do it", 'approve the plan', 'Ship it!',
  'hi', 'Hello there', 'hey, give me my gmail messages from today please', 'thanks a lot',
  'bye', 'how are you?', "what's up", 'ok', 'sure thing', 'What is the capital of France?',
  'Can you explain that?', 'please elaborate on point 2', 'who am i', 'what is my name',
  'what time is it', "what's the date", '2+2', 'what is 12 * (3 + 4)?', 'Say the word ok',
  'Define idempotent mean', 'tell me a joke', 'what is 2+2 one word',
  // tasks by topic
  'implement a REST endpoint in typescript for the users module',
  'refactor the module and add tests', 'Fix the bug in the login component',
  'research the best practices for rate limiting and compare alternatives',
  'deploy the service to kubernetes with helm', 'audit the repo for potential vulnerabilities',
  'please review the pull request against our guidelines', 'run the tests and verify the build',
  'create a dashboard artifact with a pie chart of labels', 'write docs for the api documentation',
  'design the system architecture for microservices', 'improve the user interface accessibility',
  'do a cost analysis of migrating from aws', 'send email to bob about the meeting tomorrow',
  'call me and tell me about the weather', 'remind me every morning to drink water',
  'list the available mcp tools', 'take a screenshot of my browser tabs',
  'check', 'run tests', 'test', 'update the readme please and also the changelog',
  // authoring (file mode)
  'write me a poem about the sea', 'draft a cover letter for the job',
  'create a project proposal for the new office', 'generate a README for this repo',
  'make a blog post on rust', 'hi, write me a short story',
  // stripping pasted code and markup
  'create an artifact with this code ```<html><script>function x(){}</script></html>```',
  'look at `qa-issues` label please and summarize', '<script>let a = 1;\n\nAlso refactor the module and add tests',
  '```\nconst x = 1;\n\nplease summarize the findings of the research',
  // complexity
  'Analyze the logs. Then compare the results. Additionally design a fix. And debug it. Then implement it.',
  'Please implement this:\n```js\nconsole.log(1)\n```\nand also refactor the class',
  Array.from({ length: 60 }, (_, i) => `word${i}`).join(' ') + ' implement it',
  Array.from({ length: 160 }, (_, i) => `w${i}`).join(' ') + ' research it. and also compare. Then debug. plus optimize.',
  // ambiguous and edge cases
  'something something unclear about the thing here', '', '   ', 'développer une fonction',
  'Über die Datenbank migration sprechen wir später', 'emailing the team', 'the events of yesterday',
  'qa/validate the pipeline', 'next.js app routing', 'nextxjs app routing broken today please',
  'I need a ci/cd pipeline with github actions', 'auto-scaling for the cluster',
  'check the sanity-check job and the label-count export',
];

process.stdout.write(JSON.stringify(corpus.map((message) => ({ message, node: classifyMessage(message) }))));
