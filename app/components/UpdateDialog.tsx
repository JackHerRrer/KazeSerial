'use client';

import React, { useEffect, useRef, useState } from 'react';
import Button from '@mui/material/Button';
import Dialog from '@mui/material/Dialog';
import DialogActions from '@mui/material/DialogActions';
import DialogContent from '@mui/material/DialogContent';
import DialogContentText from '@mui/material/DialogContentText';
import DialogTitle from '@mui/material/DialogTitle';
import Link from '@mui/material/Link';
import { getVersion } from '@tauri-apps/api/app';
import { openUrl } from '@tauri-apps/plugin-opener';

// Latest published release, drafts and pre-releases excluded
const LATEST_RELEASE_API = 'https://api.github.com/repos/simon0356/KazeSerial/releases/latest';

interface Release {
  version: string;
  url: string;
}

/** Numbers of a version such as "v1.2.3" or "1.2.3-beta", pre-release suffix ignored */
const versionNumbers = (version: string): number[] =>
  version.trim().replace(/^v/i, '').split(/[-+]/)[0].split('.').map(part => Number(part) || 0);

/** True when version `a` is strictly newer than version `b` */
export const isNewerVersion = (a: string, b: string): boolean => {
  const numbersA = versionNumbers(a);
  const numbersB = versionNumbers(b);
  for (let i = 0; i < Math.max(numbersA.length, numbersB.length); i++) {
    const difference = (numbersA[i] ?? 0) - (numbersB[i] ?? 0);
    if (difference !== 0) return difference > 0;
  }
  return false;
};

/** Latest release on GitHub when it is newer than the running application, null otherwise */
async function findNewerRelease(): Promise<Release | null> {
  const [currentVersion, response] = await Promise.all([
    getVersion(),
    fetch(LATEST_RELEASE_API, { headers: { Accept: 'application/vnd.github+json' } }),
  ]);
  if (!response.ok) throw new Error(`GitHub answered ${response.status} to the update check`);
  const release: { tag_name?: string; html_url?: string } = await response.json();
  if (!release.tag_name || !release.html_url) return null;
  return isNewerVersion(release.tag_name, currentVersion) ? { version: release.tag_name, url: release.html_url } : null;
}

interface UpdateDialogProps {
  // Checks once, the first time it is true
  enabled: boolean;
}

/** Tells the user, once at launch, that a newer release of KazeSerial is available on GitHub */
const UpdateDialog: React.FC<UpdateDialogProps> = ({ enabled }) => {
  const isCheckedRef = useRef(false);
  const [release, setRelease] = useState<Release | null>(null);

  useEffect(() => {
    if (!enabled || isCheckedRef.current) return;
    isCheckedRef.current = true;
    // Offline or rate limited: the user is not bothered, the next launch checks again
    findNewerRelease()
      .then(setRelease)
      .catch((err: unknown) => console.error(err));
  }, [enabled]);

  const close = () => setRelease(null);

  const openRelease = (url: string) => {
    openUrl(url).catch((err: unknown) => console.error(err));
    close();
  };

  return (
    <Dialog open={release !== null} onClose={close}>
      <DialogTitle>New version available</DialogTitle>
      <DialogContent>
        <DialogContentText>
          KazeSerial {release?.version} is available on GitHub:
        </DialogContentText>
        {release && (
          <Link
            component="button"
            variant="body2"
            onClick={() => openRelease(release.url)}
            sx={{ mt: 1, textAlign: 'left', wordBreak: 'break-all' }}
          >
            {release.url}
          </Link>
        )}
        <DialogContentText variant="caption" component="p" sx={{ mt: 2 }}>
          This check can be turned off in the Config tab.
        </DialogContentText>
      </DialogContent>
      <DialogActions>
        <Button onClick={close}>Close</Button>
        <Button variant="contained" onClick={() => release && openRelease(release.url)}>
          Open release page
        </Button>
      </DialogActions>
    </Dialog>
  );
};

export default UpdateDialog;
