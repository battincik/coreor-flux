/** Pure filtering: every supplied criterion is ANDed. */
export function filterTorrents(rows, filter) {
  const q=filter.query.trim().toLowerCase();
  return rows.filter(t=>{
    const labels=t.labels??{category:'',tags:[]};
    const text=[t.name??'',t.hash,labels.category,...labels.tags].join(' ').toLowerCase();
    const state=t.stats?.state==='error'?'error':t.stats?.state==='initializing'?'initializing':t.paused?'paused':t.stats?.finished?'complete':'active';
    return (!q||text.includes(q))&&(!filter.category||labels.category===filter.category)&&(!filter.state||state===filter.state);
  });
}
