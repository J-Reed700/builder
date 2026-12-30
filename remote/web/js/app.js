// The entry module: each module wires its own part of the page when it loads,
// so loading them all and then starting the connection is the whole program.
import { maybeSendQueued } from './areas/chat.js';
import { initialize } from './areas/connection.js';
import { followRuns } from './areas/desktop.js';
import './areas/changes.js';
import './areas/doctor.js';
import './areas/files.js';
import './areas/manage.js';
import './areas/mcp_apps.js';
import './areas/memories.js';
import './areas/schedules.js';
import './areas/sessions.js';
import './areas/settings.js';
import './areas/shell.js';
import './areas/subagents.js';
import './areas/timeline.js';
import './areas/transcript.js';
import './areas/worktrees.js';

initialize(() => { maybeSendQueued(); followRuns(); });
