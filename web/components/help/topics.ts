export interface HelpTopic {
  id: string;
  title: string;
  summary: string;
  keywords: string;
  /** The first destination must be available. The rest are offered when available. */
  destinations: readonly [string, ...string[]];
  /** Additional pages where this guide is relevant. */
  context?: readonly string[];
  write?: boolean;
  owner?: boolean;
  steps: readonly string[];
  example?: string;
  recovery: string;
}

export const helpTopics: readonly HelpTopic[] = [
  {
    id: 'sessions',
    title: 'Start a session or find earlier work',
    summary: 'Give a new request its own conversation, or reopen a draft and keep working.',
    keywords: 'chat history conversation find last month report continue retrieve yesterday search archive rename companion protected local model privacy unblock restart',
    destinations: ['sessions'],
    steps: [
      'Open Sessions in the workspace where you did the work. Choose New session for a new request, or search for a word from an earlier conversation.',
      'If you can start a session, give the request a clear deliverable. For a draft, name the audience, provide the source material, and say whether to prepare a draft or take an action.',
      'Reopen the same session to continue reviewing its messages and files.',
      'Ask Companion to open a page by its launcher name. Try “Open Appearance” or “Show me my configured models”. The page opens for you without sending its contents to Companion.',
      'If a protected conversation needs a local model you do not have, choose Start fresh. In Companion, choose New request to keep its tools and goals. Earlier messages stay in Sessions. Leave protected details out of the new chat.',
    ],
    example: 'Draft a short update for the team using the notes below. List any open questions and leave the update here for review.',
    recovery: 'If you cannot find a session, check the selected workspace first. If you have its link, open it to let Octipus find the workspace it belongs to.',
  },
  {
    id: 'finance',
    title: 'Compare budget and actuals',
    summary: 'Check the source of each difference, review a draft explanation, and export a table.',
    keywords: 'finance spreadsheet excel xlsx csv financial expense variance month monthly report totals calculation',
    destinations: ['sessions', 'documents', 'finance-example'],
    write: true,
    steps: [
      'Choose a workspace where you are allowed to use both workbooks. Open a session and attach the budget and actuals files. Give the period, currency, and the sheets to compare.',
      'Ask for actual minus budget by category, a total, and the source workbook, sheet and original cells behind each number. Ask it to list missing or unreadable sheets and mark the draft incomplete if any input is missing.',
      'Check a number against its source and verify the total. Ask for an XLSX export after the table is ready, then open the returned file and check it before sharing.',
    ],
    example: 'Budget · Marketing €10,000, Travel €5,000. Actuals · Marketing €12,000, Travel €4,500. Expected differences are +€2,000 and −€500, for a net +€1,500. Draft a short explanation for review and keep it in this session.',
    recovery: 'If a worksheet cannot be read or the result gives no source cells, supply a readable copy or the relevant rows. Keep the report marked incomplete until you can verify the figures.',
  },
  {
    id: 'files',
    title: 'Attach a file or add it to Documents',
    summary: 'Choose between sharing a file with one conversation and making it available for later search.',
    keywords: 'files pdf upload OCR document index embeddings library attach spreadsheet missing processing',
    destinations: ['documents', 'sessions', 'knowledge'],
    write: true,
    steps: [
      'For a one-off question, attach the file in a session and name the attachment in your request. Anyone who can open that session may be able to see the file.',
      'For later document search, select the intended workspace, open Documents and choose Upload. Check the document’s processing status before asking about it in a session. Search requires an embedding model, and scanned pages may need OCR.',
      'Ask for the filename and page or worksheet behind the answer so you can check what was read.',
    ],
    example: 'From the attached contract, list the renewal date and notice period. Give the page for each answer and flag any unreadable pages.',
    recovery: 'If processing fails, open the document to check the error. Try a readable copy or attach the relevant pages to the conversation. For missing document search or OCR, ask your administrator to check model setup.',
  },
  {
    id: 'find-file',
    title: 'Find an uploaded document',
    summary: 'Check that you have the right file and see whether it has finished processing.',
    keywords: 'search file upload library processing failed OCR index missing',
    destinations: ['documents', 'knowledge'],
    steps: [
      'Switch to the workspace where the file was uploaded, then open Documents and search by filename.',
      'Open the matching file to check its details and status. If it is still processing, wait for the status to change before using it as a source.',
    ],
    recovery: 'If the file is absent, check the conversation where it was originally attached or ask the person who uploaded it to verify the workspace.',
  },
  {
    id: 'outlook',
    title: 'Connect Outlook or Gmail',
    summary: 'Sign in to Microsoft 365 or Google Workspace and open your personal inbox.',
    keywords: 'connect email mail outlook Microsoft google gmail oauth account mailbox sign in reconnect',
    destinations: ['personal-inbox', 'integrations'],
    context: ['mail'],
    steps: [
      'In your personal workspace, open Accounts & services and choose Microsoft 365 or Google Workspace.',
      'Sign in with the intended account and check the requested access before approving it. Open Mail and choose that mailbox.',
      'Check that a recent message appears before asking Octipus to work with your inbox.',
    ],
    recovery: 'If the provider is unavailable, ask your administrator to check that the integration is configured. If mail stops updating, check the connection in Accounts & services and reconnect with the same account.',
  },
  {
    id: 'imap',
    owner: true,
    title: 'Connect an IMAP or POP3 mailbox',
    summary: 'Add a personal or shared mailbox with the incoming server and, if needed, SMTP.',
    keywords: 'connect email imap pop pop3 smtp receive sync app password inbox',
    destinations: ['mailboxes', 'mail'],
    write: true,
    steps: [
      'Choose the personal or shared workspace that should own the mailbox. In a shared workspace, the owner manages its mailboxes.',
      'In Mailboxes, choose Add mailbox and use the incoming server and credentials provided by your mail provider. Configure SMTP if this mailbox should send.',
      'Use Test login after saving. Open Mail and check that recent messages appear in the intended mailbox and workspace.',
    ],
    recovery: 'If Last sync failed appears, check the error and the saved server and sign-in information in Mailboxes. Select Refresh in Mail after correcting the connection.',
  },
  {
    id: 'mail-draft',
    title: 'Prepare and review an email draft',
    summary: 'Check the selected mailbox, recipients and attachments before sending.',
    keywords: 'email reply send draft compose mailbox undo sent',
    destinations: ['mail'],
    write: true,
    steps: [
      'In Mail, select the intended mailbox, then open an existing message and choose Reply, or choose Compose to start a new message.',
      'Check the sender, To and Cc recipients, body and any attachments. For a saved IMAP draft or Google or Microsoft reply, use Drafts to return to it.',
      'When you intend to send, choose Send and review the confirmation before choosing Send now. Check the message in Sent and follow up on any error.',
    ],
    recovery: 'If sending fails, check the error and confirm you can send from that mailbox. When the result is uncertain, check Sent before attempting to send again.',
  },
  {
    id: 'schedule',
    title: 'Schedule a recurring draft',
    summary: 'Set a repeat time, tell the agent where to read, and check the first run.',
    keywords: 'automation recurring routine monthly cron scheduled task repeat pause resume background',
    destinations: ['hooks', 'triggers'],
    write: true,
    steps: [
      'In Schedules & hooks, choose New Automation and the Schedule trigger. Pick a repeat time and confirm it in Calendar.',
      'Choose an agent action and give it a clear prompt, accessible sources, and a place to leave the draft. Check that the schedule has the model and permissions it needs to run in the background.',
      'After the first run, open Execution Log and check the actual output. To stop future runs, use Pause on the row in Scheduled Tasks.',
    ],
    example: 'On the first day of each month, draft a summary from the approved reports in this workspace. Flag any missing input. Leave the draft for review.',
    recovery: 'If a run failed or is missing, check the schedule and Execution Log. Correct the missing input or ask the workspace owner to fix access before resuming.',
  },
  {
    id: 'approvals',
    title: 'Review a waiting approval',
    summary: 'See what is waiting for you and decide which action to allow.',
    keywords: 'why waiting needs you blocked pending approval authorize approve refuse deny request permission',
    destinations: ['activity', '/permissions'],
    context: ['agents', 'sessions', 'today'],
    steps: [
      'Open Notifications and look for Needs you, or open Activity and select the Approvals filter. Open the request and check which workspace and conversation it came from.',
      'Read the requested action, its destination, and the scope and expiry of any grant the UI offers. Choose the narrowest approval that covers the work, or deny it if the action is unexpected.',
      'Return to the originating work and check the outcome. An approval means the action can proceed, and the run can still fail.',
    ],
    recovery: 'If you are not the person who can decide, share the action name and originating session with the workspace owner. Ask the agent to revise the request if its scope is unclear.',
  },
  {
    id: 'vault',
    title: 'Connect a service without sharing your password in chat',
    summary: 'Review a vault draft, enter a private key or login, and let the session continue.',
    keywords: 'vault draft credentials secret login username password token API key connection sign in',
    destinations: ['/secrets', 'sessions'],
    context: ['sessions'],
    steps: [
      'Tell the agent which service you need and ask for a vault draft. Never paste the credentials into a chat message.',
      'In Review vault draft, verify the site address and the requested actions. Decline if you do not recognize the service or the access looks too broad.',
      'Enter the private fields in the dialog. Save and allow this API enables the connection for authorized agents. Only save leaves the proposed API disabled. Existing connections keep using a replaced key.',
    ],
    example: 'Prepare a vault draft to read reports from our accounting service. Ask only for read access.',
    recovery: 'Review later clears the fields. Reopen the draft in the session within an hour. Use Secrets to review a saved entry or remove its API connection.',
  },
  {
    id: 'access',
    title: 'Fix missing workspace or tool access',
    summary: 'Check your workspace and find the person who can restore access.',
    keywords: 'permissions roles read only viewer access denied forbidden missing workspace team owner invite share data folder secret',
    destinations: ['/permissions', 'manage-space', 'environments'],
    steps: [
      'Use the workspace picker to confirm you are in the intended space. A viewer can read shared items, while changes require edit access.',
      'When a tool is blocked, open Permissions and check the policy for the requested action and scope. Check Environments if the agent is looking for a file on the wrong machine or in a folder it cannot reach.',
      'Ask the workspace owner for the specific workspace role, folder, or connection you need. If you own the space, use Manage this space to review membership and connections.',
    ],
    recovery: 'If the workspace or feature is absent, give its name and the exact message to the owner or administrator. Keep passwords and tokens out of the conversation.',
  },
  {
    id: 'recovery',
    title: 'Recover a failed or interrupted run',
    summary: 'Check for a saved result or a side effect before retrying.',
    keywords: 'retry recover failure error timeout connection stalled failed interrupted uncertain reset lost run',
    destinations: ['activity', 'agent-history', 'sessions', 'security'],
    context: ['agents', 'run-trace', 'hooks'],
    steps: [
      'Open the original conversation or Activity and read the last reported status. Check Mission control history for a run that has already ended.',
      'If the run may have sent a message, modified a record or created a file, check that destination for the result. A lost connection can leave the outcome unknown.',
      'When safe to repeat, use Try again if the session offers it, or send a follow-up that names the step to resume and lists what already happened.',
    ],
    recovery: 'If the run still cannot proceed, give the owner the time, workspace, run or session link, and error text. For account recovery settings, open Security & recovery.',
  },
  {
    id: 'business',
    title: 'Follow a case, contact or record',
    summary: 'Find a case’s linked people, records and follow-ups, or review a form’s access.',
    keywords: 'business cases case records forms contacts customer organization CRM matter follow up public guest link',
    destinations: ['cases', 'contacts', 'records'],
    steps: [
      'In the correct workspace, open Cases and search the title or summary. If you still cannot find it, change the status filter to All.',
      'Open the case and review its linked items and follow-ups. Use Contacts for people and organizations, and Records & forms for structured entries and form links.',
      'If you can edit, use Follow-up to name the next action and set a reminder date. Review which information a form collects and who should receive the link before sharing it.',
    ],
    recovery: 'If a case or related item is missing, ask the owner to confirm its workspace and whether you have access. If an active form link reached the wrong audience, ask an editor to review and revoke it.',
  },
  {
    id: 'enable-feature',
    title: 'Set up a missing feature for your installation',
    summary: 'Check modules and model assignments when a workspace feature is unavailable.',
    keywords: 'admin configuration enable install disabled module business mail embedding model topics unavailable feature',
    destinations: ['/topics', 'modules', 'health', '/models'],
    steps: [
      'Open Modules and check whether the feature is enabled. Review any dependencies before changing it, since this setting belongs to the installation.',
      'In Topic assignments, check the model for the affected work. For a missing model or a provider connection problem, check Available models & providers.',
      'Return to the destination and verify it with a small example. For document search, use a known file and check that the result identifies its source.',
    ],
    recovery: 'Check Health and the feature’s error message before asking the operator to repair a provider or other service.',
  },
];
