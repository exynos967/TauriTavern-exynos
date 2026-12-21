import { createByteCommits } from './byte-commit.js';

export function createWorldInfoCommits({ request }) {
    const commits = createByteCommits();
    return {
        begin_world_info_commit: commits.begin,
        append_world_info_commit_chunk: commits.append,
        finish_world_info_commit: args => { request('/api/worldinfo/edit', commits.finish(args).text); },
        abort_world_info_commit: commits.abort,
    };
}
