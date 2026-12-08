// The instance's community-part policy and the "unreviewed parts" band
// (plan 16 §10.1-4, §11.5 P4):
// - `GET /api/v1/agent-community-policy`: whether community (unreviewed)
//   parts are forbidden, who changed it last, how many are published;
// - `PUT /api/v1/admin/agent-community-policy` `{forbidden}`: an
//   administrator's web session only (the server decides again);
// - `GET …/merge-requests/{iid}/agent-lock`: the community parts the source
//   branch's lock pins (the band's data).
// Keys start with ['agentPolicy'].
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';

import { call } from './client';
import { useApi } from './context';
import type { components } from './schema.gen';

type S = components['schemas'];
export type CommunityPolicy = S['CommunityPolicyBody'];
export type MergeRequestAgentLock = S['MergeRequestAgentLockBody'];

export const agentPolicyKeys = {
  policy: ['agentPolicy', 'policy'] as const,
  mrLock: (project: number, iid: number) => ['agentPolicy', 'mrLock', project, iid] as const,
};

/** The instance's policy (every signed-in account reads it). */
export function useCommunityPolicy(enabled = true) {
  const api = useApi();
  return useQuery({
    queryKey: agentPolicyKeys.policy,
    queryFn: ({ signal }) => call(() => api.GET('/api/v1/agent-community-policy', { signal })),
    enabled,
  });
}

/** Forbid or allow community parts (an administrator's web session). */
export function useSetCommunityPolicy() {
  const api = useApi();
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (forbidden: boolean) =>
      call(() => api.PUT('/api/v1/admin/agent-community-policy', { body: { forbidden } })),
    onSuccess: (policy) => {
      queryClient.setQueryData(agentPolicyKeys.policy, policy);
      void queryClient.invalidateQueries({ queryKey: ['agentPolicy', 'mrLock'] });
    },
  });
}

/** The community parts of a merge request's source branch lock. */
export function useMergeRequestAgentLock(project: number, iid: number) {
  const api = useApi();
  return useQuery({
    queryKey: agentPolicyKeys.mrLock(project, iid),
    queryFn: ({ signal }) =>
      call(() =>
        api.GET('/api/v1/projects/{id}/merge-requests/{iid}/agent-lock', {
          signal,
          params: { path: { id: project, iid: String(iid) } },
        }),
      ),
  });
}
