import { z } from 'zod';

const id = z.string().regex(/^[a-z0-9-]+$/);
export const progressSchema = z.object({
  state: z.enum(['normal', 'paused', 'error', 'indeterminate']),
  value: z.number().int().min(0).max(100),
});
const backendSchema = z.object({
  id,
  name: z.string(),
  hostname: z.string(),
  description: z.string(),
  status: z.enum(['online', 'offline']),
  latencyMs: z.number().nonnegative().nullable(),
});
const applicationSchema = z.object({
  id,
  backendId: id,
  name: z.string(),
  kind: z.enum(['editor', 'browser', 'terminal', 'music', 'files', 'design']),
  capabilities: z.object({
    recentDocuments: z.boolean(),
    media: z.boolean(),
    progress: z.boolean(),
  }),
});
const windowSchema = z.object({
  id,
  applicationId: id,
  title: z.string(),
  subtitle: z.string(),
  progress: progressSchema.nullable(),
});
const documentSchema = z.object({
  id,
  applicationId: id,
  windowId: id,
  name: z.string(),
  location: z.string(),
  modifiedAt: z.iso.datetime(),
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
  mode: z.literal('demo'),
  backends: z.array(backendSchema),
  applications: z.array(applicationSchema),
  windows: z.array(windowSchema),
  documents: z.array(documentSchema),
  mediaSessions: z.array(mediaSchema),
  mappings: z.array(z.object({ windowId: id, documentId: id.nullable() })),
});

export type DirectorySnapshot = z.infer<typeof snapshotSchema>;
export type Backend = z.infer<typeof backendSchema>;
export type RemoteApplication = z.infer<typeof applicationSchema>;
export type RemoteWindow = z.infer<typeof windowSchema>;
export type RecentDocument = z.infer<typeof documentSchema>;
export type MediaSession = z.infer<typeof mediaSchema>;
export type Progress = z.infer<typeof progressSchema>;
export type MediaAction = 'toggle' | 'previous' | 'next';

export interface WindowEntry {
  window: RemoteWindow;
  application: RemoteApplication;
  backend: Backend;
  media: MediaSession | undefined;
  documents: RecentDocument[];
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
        documents: snapshot.documents.filter(
          (doc) =>
            doc.applicationId === application.id && doc.windowId === window.id,
        ),
        mapped: snapshot.mappings.some(
          (mapping) => mapping.windowId === window.id,
        ),
      },
    ];
  });
}
