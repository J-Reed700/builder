// The entry module: each module wires its own part of the page when it loads,
// so loading them all and then starting the connection is the whole program.
import { maybeSendQueued } from './chat.js';
import { initialize } from './connection.js';
import './doctor.js';
import './files.js';
import './manage.js';
import './memories.js';
import './schedules.js';
import './sessions.js';
import './settings.js';
import './shell.js';
import './transcript.js';

initialize(maybeSendQueued);
