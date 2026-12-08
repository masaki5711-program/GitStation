// The merge request's "未審査の部品を含む — 自動マージされません" band (plan 16
// §11.5 P4): the community parts its source branch's agent lock pins
// (`GET …/agent-lock`). Advice: auto-merge's own stop (forge/risk keeps
// agent_config) does not depend on it, so a failed read shows nothing.
import { useMergeRequestAgentLock } from '../../api/agentPolicy';
import { UnreviewedBand } from '../marketplace/UnreviewedBand';

export function UnreviewedPartsBand({ projectId, iid }: { projectId: number; iid: number }) {
  const read = useMergeRequestAgentLock(projectId, iid);
  if (read.data === undefined || !read.data.unreviewed) return null;
  return <UnreviewedBand parts={read.data.community_parts} forbidden={read.data.community_forbidden} />;
}
