// CPU time and memory of another process, on Windows and Linux.
// cpuMs: user + kernel time; ws: current resident set; peak: peak resident set.

import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';

const linuxStats = pid => {
  // Fields 14 and 15 of /proc/<pid>/stat are utime and stime in clock ticks;
  // the comm field may hold spaces, so count from the closing parenthesis.
  const stat = readFileSync(`/proc/${pid}/stat`, 'utf8');
  const fields = stat.slice(stat.lastIndexOf(')') + 2).split(' ');
  const ticks = Number(fields[11]) + Number(fields[12]);
  const hz = Number(execFileSync('getconf', ['CLK_TCK'], { encoding: 'utf8' }).trim());
  const status = readFileSync(`/proc/${pid}/status`, 'utf8');
  const kb = name => Number(status.match(new RegExp(`^${name}:\\s+(\\d+) kB`, 'm'))[1]) * 1024;
  return { cpuMs: (ticks * 1000) / hz, ws: kb('VmRSS'), peak: kb('VmHWM') };
};

const windowsStats = pid => {
  const out = execFileSync('powershell', ['-NoProfile', '-Command', `$p = Get-Process -Id ${pid}; "$($p.TotalProcessorTime.TotalMilliseconds) $($p.WorkingSet64) $($p.PeakWorkingSet64)"`], { encoding: 'utf8' }).trim();
  const [cpuMs, ws, peak] = out.split(/\s+/).map(Number);
  return { cpuMs, ws, peak };
};

export const processStats = pid => (process.platform === 'win32' ? windowsStats(pid) : linuxStats(pid));
