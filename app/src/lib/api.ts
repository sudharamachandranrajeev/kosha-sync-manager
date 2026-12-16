// The window's calls into Kosha. Each one is a command in src-tauri/src/lib.rs.
import { invoke } from '@tauri-apps/api/core'

export type Mode = 'both' | 'send' | 'receive' | 'upload' | 'off'
export type Look = 'ok' | 'syncing' | 'paused' | 'needs'

export interface Rule {
  path: string
  mode: Mode
}

export interface Folder {
  device: string
  root: string
  path: string
  mode: Mode
  rules?: Rule[]
  paused: boolean
  /** Files older than this (seconds) that Kosha never saw stay out. */
  since?: number
  wifiOnly?: boolean
  chargingOnly?: boolean
  /** Parts backed up from here but not synced here (node_modules, /Project/models). */
  skip?: string[]
}

export type Kind =
  | 'files'
  | 'git'
  | 'secrets'
  | 'media'
  | 'models'
  | 'packages'
  | 'build'
  | 'tools'
  | 'cache'
  | 'images'

/** One thing to tick: a folder, or files of one type in a project. */
export interface ChoiceItem {
  pattern: string
  sample: string
  size: number
  files: number
  synced: boolean
}

export interface ChoiceGroup {
  kind: Kind
  label: string
  reason: string
  size: number
  files: number
  /** Empty for the project's own files: they follow the project's tick. */
  items: ChoiceItem[]
  syncedByDefault: boolean
}

export interface ChoiceProject {
  /** Empty for the files at the top of the folder. */
  name: string
  pattern: string
  sample: string
  size: number
  files: number
  synced: boolean
  groups: ChoiceGroup[]
}

export interface Choices {
  skip: string[]
  rules: Rule[]
  projects: ChoiceProject[]
  totals: { bytes: number; files: number; syncedBytes: number; syncedFiles: number }
}

export interface FolderView extends Folder {
  /** Files from other devices this computer cannot hold under their names ("path: why"). */
  refused: string[]
  files: number
  bytes: number
  lastSynced: number | null
  conflicts: number
  exists: boolean
  /** Why this folder waits by its own rule ("waiting for Wi-Fi"). */
  waiting: string | null
  /** Where it is, in words, instead of a path that means nothing to a person. */
  place: string | null
}

export interface Dirs {
  path: string
  /** null at the top: the chooser goes no higher. */
  parent: string | null
  dirs: string[]
  camera: string | null
}

export interface FolderOptions {
  fromNow?: boolean
  wifiOnly?: boolean
  chargingOnly?: boolean
}

export interface BrowseFolder {
  root: string
  files: number
  size: number
  /** Synced on this device. */
  here: boolean
}

export interface Entry {
  name: string
  dir: boolean
  size: number
  files: number
  changed: number
  /** The device that made this version (files only). */
  from: string
}

export interface Kept {
  written: number
  already: number
  place: string
}

export interface Need {
  kind: 'failed' | 'held' | 'conflicts' | 'damaged' | 'missing' | 'refused'
  root: string
  text: string
}

export interface Overview {
  signedIn: boolean
  email: string | null
  server: string | null
  storage: string | null
  look: Look
  sentence: string
  needs: Need[]
  folders: FolderView[]
  paused: string | null
  pausedUntil: number | null
  lastContact: number | null
  phone: boolean
  update: UpdateView | null
}

/** A newer version on offer. */
export interface UpdateView {
  version: string
  notes: string | null
  page: string
  manifest: string
  test: boolean
  date: string | null
  /** This copy installs it itself; otherwise Update opens the release page. */
  canInstall: boolean
}

export interface UpdateSettings {
  check: boolean
  tests: boolean
  current: string
  kind: 'installer' | 'appImage' | 'pacman' | 'portable' | 'android' | 'other'
  canInstall: boolean
}

export interface QrView {
  state: 'scan' | 'password' | 'done' | 'expired'
  flow: string
  svg: string | null
}

export interface Sub {
  name: string
  path: string
  mode: Mode
  ruled: boolean
}

export interface Preview {
  files: number
  bytes: number
  more: boolean
}

export interface Conflict {
  root: string
  path: string
  copy: string
  device: string
  at: number
}

export interface Trashed {
  root: string
  when: string
  path: string
  size: number
}

export interface Version {
  n: number
  size: number
  at: number
  deleted: boolean
  current: boolean
  device: string
}

export interface Activity {
  at: number
  root: string
  kind: 'sent' | 'deleted' | 'received' | 'trashed' | 'conflict' | 'failed'
  path: string
}

export interface Settings {
  pauseOnBattery: boolean
  pauseOnMetered: boolean
  autostart: boolean
  /** This device's name in the account. Change it with renameDevice. */
  deviceName: string
}

export const api = {
  status: () => invoke<Overview>('status'),
  signIn: (server: string, email: string, password: string) =>
    invoke<'ok' | 'recovery'>('sign_in', { server, email, password }),
  unlock: (key: string) => invoke<void>('unlock', { key }),
  signOut: () => invoke<void>('sign_out'),
  connectKey: (url: string, key: string) => invoke<void>('connect_key', { url, key }),
  qrStart: (url: string) => invoke<QrView>('qr_start', { url }),
  qrPoll: (url: string, flow: string) => invoke<QrView>('qr_poll', { url, flow }),
  qrPassword: (url: string, flow: string, password: string) =>
    invoke<QrView>('qr_password', { url, flow, password }),
  pickFolder: () => invoke<string | null>('pick_folder'),
  folderAdd: (
    root: string,
    path: string,
    mode: Mode,
    options: FolderOptions = {},
    choice: { skip: string[]; rules: Rule[] } | null = null,
  ) => invoke<void>('folder_add', { root, path, mode, options, skip: choice?.skip, rules: choice?.rules }),
  chooseScan: (path: string, root: string) => invoke<Choices>('choose_scan', { path, root }),
  chooseSet: (mode: Mode, skip: string[], rules: Rule[], parts: [string, string][], on: boolean) =>
    invoke<Choices>('choose_set', { mode, skip, rules, parts, on }),
  chooseRecommended: (mode: Mode, rules: Rule[]) => invoke<Choices>('choose_recommended', { mode, rules }),
  chooseClose: () => invoke<void>('choose_close'),
  newFolderInfo: () => invoke<{ device: string; shared: string[] }>('new_folder_info'),
  folderSize: (path: string) => invoke<Preview>('folder_size', { path }),
  listDirs: (path: string | null = null) => invoke<Dirs>('list_dirs', { path }),
  folderSave: (folder: Folder) => invoke<void>('folder_save', { folder }),
  folderRemove: (root: string) => invoke<void>('folder_remove', { root }),
  subfolders: (root: string, rel: string) => invoke<Sub[]>('subfolders', { root, rel }),
  preview: (root: string, rel: string) => invoke<Preview>('preview', { root, rel }),
  allowDeletions: (root: string) => invoke<void>('allow_deletions', { root }),
  syncNow: () => invoke<void>('sync_now'),
  conflicts: () => invoke<Conflict[]>('conflicts'),
  resolve: (c: Conflict, keep: 'mine' | 'theirs' | 'both') =>
    invoke<void>('resolve', { root: c.root, conflict: { copy: c.copy }, keep }),
  trash: () => invoke<Trashed[]>('trash'),
  untrash: (t: Trashed) => invoke<string>('untrash', { root: t.root, when: t.when, path: t.path }),
  history: (root: string, path: string) => invoke<Version[]>('history', { root, path }),
  restoreVersion: (root: string, path: string, n: number) =>
    invoke<string>('restore_version', { root, path, n }),
  activity: (root: string | null) => invoke<Activity[]>('activity', { root }),
  settings: () => invoke<Settings>('settings'),
  saveSettings: (settings: Settings) => invoke<void>('save_settings', { settings }),
  updateSettings: () => invoke<UpdateSettings>('update_settings'),
  saveUpdateSettings: (checkUpdates: boolean, tests: boolean) =>
    invoke<void>('save_update_settings', { checkUpdates, tests }),
  dismissUpdate: (skip: boolean) => invoke<void>('dismiss_update', { skip }),
  openRelease: () => invoke<void>('open_release'),
  installUpdate: () => invoke<void>('install_update'),
  renameDevice: (name: string) => invoke<void>('rename_device', { name }),
  pause: (minutes: number) => invoke<void>('pause', { minutes }),
  checkNow: () => invoke<{ packsChecked: number; packsBad: string[] }>('check_now'),
  quit: () => invoke<void>('quit_app'),
  browseFolders: () => invoke<BrowseFolder[]>('browse_folders'),
  browse: (root: string, dir: string) => invoke<Entry[]>('browse', { root, dir }),
  keep: (root: string, path: string) => invoke<Kept>('keep', { root, path }),
  openFile: (root: string, path: string) => invoke<void>('open_file', { root, path }),
  storageAccess: () => invoke<{ granted: boolean }>('storage_access'),
  askStorageAccess: () => invoke<void>('ask_storage_access'),
  background: () => invoke<{ phone: boolean; exempt: boolean; lastPass: number | null }>('background'),
  askBackground: () => invoke<void>('ask_background'),
}

/** An error from a command, as a sentence. */
export function why(e: unknown): string {
  return typeof e === 'string' ? e : e instanceof Error ? e.message : String(e)
}

export function ago(secs: number | null | undefined): string {
  if (!secs) return 'never'
  const d = Math.max(0, Date.now() / 1000 - secs)
  if (d < 60) return 'just now'
  if (d < 3600) return `${Math.floor(d / 60)} min ago`
  if (d < 86400) return `${Math.floor(d / 3600)} h ago`
  return new Date(secs * 1000).toLocaleString()
}

export function when(secs: number): string {
  return new Date(secs * 1000).toLocaleString()
}

export function size(b: number): string {
  const u = ['B', 'KB', 'MB', 'GB', 'TB']
  let i = 0
  while (b >= 1024 && i < u.length - 1) {
    b /= 1024
    i++
  }
  return `${i ? b.toFixed(1) : b} ${u[i]}`
}

export const modeText: Record<Mode, string> = {
  both: 'Both ways',
  send: 'Send only',
  receive: 'Receive only',
  upload: 'Upload only',
  off: 'Not synced',
}
