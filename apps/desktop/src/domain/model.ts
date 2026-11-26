import { z } from 'zod';

const id = z.string().regex(/^[a-z0-9-]+$/);
// Configured launcher IDs also allow uppercase letters, periods and underscores.
const launcherToken = z.string().regex(/^[A-Za-z0-9._-]+$/);
const launchEntry = z.object({
  token: launcherToken,
  label: z.string(),
});
export const remoteSearchResultsSchema = z.object({
  applications: z.array(launchEntry).max(32),
  truncated: z.boolean(),
});
export type RemoteSearchResults = z.infer<typeof remoteSearchResultsSchema>;
export type RemoteLaunchTarget =
  { kind: 'launcher'; token: string } | { kind: 'path'; path: string };
export const remoteProfileSchema = z.object({
  id,
  name: z.string(),
  address: z.string(),
  identityPath: z.string(),
  autoConnect: z.boolean(),
});
export type RemoteProfile = z.infer<typeof remoteProfileSchema>;
export type RemoteProfileDraft = Omit<RemoteProfile, 'id'> & { id?: string };
export const progressSchema = z.object({
  state: z.enum(['normal', 'paused', 'error', 'indeterminate']),
  value: z.number().int().min(0).max(100),
});
const backendSchema = z.object({
  id,
  name: z.string(),
  hostname: z.string(),
  description: z.string(),
  status: z.enum(['connecting', 'online', 'restricted', 'offline']),
  latencyMs: z.number().nonnegative().nullable(),
  commands: z
    .object({
      launchers: z.array(launchEntry),
      launcherWindows: z.record(launcherToken, id).optional(),
      closeApps: z.record(id, id),
      launchScope: id.nullable().optional(),
      appSearch: z.boolean().optional(),
      launchByPath: z.boolean().optional(),
      returnControl: id.nullable(),
    })
    .default({ launchers: [], closeApps: {}, returnControl: null }),
  exchange: z.object({ targetId: id, token: id }).nullable().default(null),
  microphone: z
    .object({ targetId: id, token: id, enabled: z.boolean() })
    .nullable()
    .default(null),
});
const applicationSchema = z.object({
  id,
  backendId: id,
  name: z.string(),
  kind: z.enum([
    'generic',
    'editor',
    'browser',
    'terminal',
    'music',
    'files',
    'design',
  ]),
  iconUrl: z.string().min(1).nullable(),
  capabilities: z.object({
    media: z.boolean(),
    progress: z.boolean(),
  }),
});
const thumbnailSchema = z.object({
  url: z.string().min(1),
  width: z.number().int().positive(),
  height: z.number().int().positive(),
});
export const assetKindSchema = z.enum(['Icon', 'Thumbnail', 'TaskbarProgress']);
export type AssetKind = z.infer<typeof assetKindSchema>;
export const artworkSchema = z.discriminatedUnion('kind', [
  z.object({ kind: z.literal('image'), value: thumbnailSchema }),
  z.object({ kind: z.literal('progress'), value: progressSchema }),
  z.object({ kind: z.literal('unavailable') }),
]);
export type Artwork = z.infer<typeof artworkSchema>;
const windowSchema = z.object({
  id,
  applicationId: id,
  title: z.string(),
  subtitle: z.string(),
  progress: progressSchema.nullable(),
  thumbnail: thumbnailSchema.nullable(),
});
const mediaSchema = z
  .object({
    id,
    applicationId: id,
    playing: z.boolean(),
    trackIndex: z.number().int().nonnegative(),
    tracks: z
      .array(
        z.object({
          title: z.string(),
          artist: z.string(),
          duration: z.string(),
        }),
      )
      .min(1),
  })
  .refine(
    (media) => media.trackIndex < media.tracks.length,
    'Invalid media track index',
  );
export const snapshotSchema = z.object({
  revision: z.number().int().nonnegative(),
  mode: z.enum(['demo', 'remote']),
  backends: z.array(backendSchema),
  applications: z.array(applicationSchema),
  windows: z.array(windowSchema),
  displays: z
    .array(
      z.object({
        id,
        backendId: id,
        name: z.string(),
        width: z.number().int().positive(),
        height: z.number().int().positive(),
        primary: z.boolean(),
        mapped: z.boolean(),
      }),
    )
    .default([]),
  mediaSessions: z.array(mediaSchema),
  mappings: z.array(z.object({ windowId: id })),
});

export type DirectorySnapshot = z.infer<typeof snapshotSchema>;
export type Backend = z.infer<typeof backendSchema>;
export type RemoteApplication = z.infer<typeof applicationSchema>;
export type RemoteWindow = z.infer<typeof windowSchema>;
export type WindowThumbnail = z.infer<typeof thumbnailSchema>;
export type MediaSession = z.infer<typeof mediaSchema>;
export type Progress = z.infer<typeof progressSchema>;
export type MediaAction = 'toggle' | 'previous' | 'next';

export interface WindowEntry {
  window: RemoteWindow;
  application: RemoteApplication;
  backend: Backend;
  media: MediaSession | undefined;
  mapped: boolean;
}

export function windowEntries(snapshot: DirectorySnapshot): WindowEntry[] {
  return snapshot.windows.flatMap((window) => {
    const application = snapshot.applications.find(
      (app) => app.id === window.applicationId,
    );
    const backend = snapshot.backends.find(
      (item) => item.id === application?.backendId,
    );
    if (!application || !backend) return [];
    return [
      {
        window,
        application,
        backend,
        media: snapshot.mediaSessions.find(
          (media) => media.applicationId === application.id,
        ),
        mapped: snapshot.mappings.some(
          (mapping) => mapping.windowId === window.id,
        ),
      },
    ];
  });
}
