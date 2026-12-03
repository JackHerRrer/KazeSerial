import { DEFAULT_TIMESTAMP_FORMAT } from '../utils/timestamp';

// Line ending appended to a text sent to the serial port
export type LineEnding = 'none' | 'lf' | 'cr' | 'crlf';

// Application settings edited in the Config tab, persisted to AppConfig/app_config.json
export type AppConfig = {
  showLineNumbers: boolean;
  // Overview of the log on the right side of the main terminal, as in VS Code
  showMinimap: boolean;
  showTimestamps: boolean;
  // Timestamps are part of the line text: selectable, copied and saved
  timestampsInText: boolean;
  // Only show a timestamp on a line arriving after `timestampInactivityMs` without any line
  timestampsAfterInactivityOnly: boolean;
  timestampInactivityMs: number;
  // Format of the timestamp column, see formatTimestamp
  timestampFormat: string;
  // Port of the MCP server; the server itself is never started automatically
  mcpPort: number;
  // New lines get a background highlight fading out over `newLineHighlightMs`
  highlightNewLines: boolean;
  newLineHighlightMs: number;
  newLineHighlightColor: string; // #rrggbbaa, the alpha sets how visible it is
  // When the serial port is lost, wait for it to come back and reopen it (applied on Connect)
  autoReconnect: boolean;
  // Automatic save of the serial log to files, written by the backend (see log_file.rs)
  logFileEnabled: boolean;
  logFileFolder: string; // empty for the default folder
  // A file holds at most `logFileMaxLines` lines, and only the `logFileMaxFiles` most recent are kept
  logFileRotation: boolean;
  logFileMaxFiles: number;
  logFileMaxLines: number;
  // Chosen in the send bar under the main terminal
  sendLineEnding: LineEnding;
  // At launch, look for a newer release on GitHub and tell the user about it
  checkForUpdates: boolean;
};

export const DEFAULT_APP_CONFIG: AppConfig = {
  showLineNumbers: false,
  showMinimap: true,
  showTimestamps: true,
  timestampsInText: false,
  timestampsAfterInactivityOnly: true,
  timestampInactivityMs: 500,
  timestampFormat: DEFAULT_TIMESTAMP_FORMAT,
  mcpPort: 9339,
  highlightNewLines: true,
  newLineHighlightMs: 3000,
  newLineHighlightColor: '#7896b429',
  autoReconnect: true,
  logFileEnabled: true,
  logFileFolder: '',
  logFileRotation: true,
  logFileMaxFiles: 10,
  logFileMaxLines: 10000,
  sendLineEnding: 'lf',
  checkForUpdates: true,
};
