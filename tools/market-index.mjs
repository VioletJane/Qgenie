// Read only public metadata. Never check out, import or execute submitted code.
import { writeFile } from 'node:fs/promises';
import { pathToFileURL } from 'node:url';

async function request(url,limit=4*1024*1024) {
  const headers={'User-Agent':'Qgenie-Market'};
  if(new URL(url).hostname==='api.github.com' && process.env.GITHUB_TOKEN)
    headers.Authorization='Bearer '+process.env.GITHUB_TOKEN;
  const res=await fetch(url,{headers,signal:AbortSignal.timeout(15000)});
  if(res.status===404)return null;
  if(!res.ok)throw Error('GitHub HTTP '+res.status);
  let size=0;
  const chunks=[];
  for await(const chunk of res.body){
    if((size+=chunk.length)>limit)throw Error('Response too large');
    chunks.push(chunk);
  }
  return JSON.parse(Buffer.concat(chunks).toString());
}

export async function collect(get=request, requireValid=false) {
  const rows=new Map();
  for(let page=1;page<=10;page++){
    const data=await get('https://api.github.com/search/repositories?q=topic:qgenie-plugin+archived:false&sort=stars&per_page=100&page='+page);
    if(!data?.items || data.incomplete_results)throw Error('Incomplete GitHub search');
    if(page===1 && Array.isArray(data.items) && !data.items.length && data.total_count===0)return [];
    for(const r of data.items){
      const repo=r.full_name;
      if(!/^[\w.-]+\/[\w.-]+$/.test(repo)||r.private||r.archived||r.disabled||!r.topics?.includes('qgenie-plugin'))continue;
      try{
        const rel=await get('https://api.github.com/repos/'+repo+'/releases/latest');
        if(!rel||rel.draft||rel.prerelease||!['plugin.zip','manifest.json'].every(name=>rel.assets.some(a=>a.name===name)))continue;
        if(!/^v?\d{1,10}(\.\d{1,10}){0,2}$/.test(rel.tag_name)||
          rel.tag_name.replace(/^v/,'').split('.').some(n=>Number(n)>4294967295))continue;
        const m=await get('https://github.com/'+repo+'/releases/download/'+rel.tag_name+'/manifest.json',262144);
        if(!m||typeof m.id!=='string'||typeof m.version!=='string'||m.version.length>24||m.version!==rel.tag_name.replace(/^v/,'')||
          !/^[a-z0-9][a-z0-9_.-]{0,62}[a-z0-9]$/.test(m.id)||m.id.includes('..')||
          typeof m.name!=='string'||!m.name.trim()||[...m.name].length>40||
          (m.api!=null&&(!Number.isInteger(m.api)||m.api<1||m.api>4294967295))||
          (m.minHost!=null&&(typeof m.minHost!=='string'||m.minHost.length>24))||
          (m.platforms!=null&&(!Array.isArray(m.platforms)||m.platforms.length>8||m.platforms.some(s=>typeof s!=='string'||s.length>24))))continue;
        rows.set(r.id,{repo,repository:r.id,stars:r.stargazers_count,updated:rel.published_at,
          id:m.id,name:m.name,version:m.version,description:String(m.description||'').slice(0,400),
          api:m.api,min_host:m.minHost,platforms:m.platforms||[]});
      }catch(e){
        if(/HTTP (403|429)/.test(e.message))throw e;
        console.warn('Skipping',repo);
      }
    }
    if(data.items.length<100)break;
    if(page<10)await new Promise(resolve=>setTimeout(resolve,2200));
  }
  if(requireValid && !rows.size)throw Error('No valid releases; keeping previous index');
  return [...rows.values()];
}

if(process.argv[1] && import.meta.url===pathToFileURL(process.argv[1]).href){
  const rows=await collect(request,true);
  if(!rows.length){
    console.log('No public plugin repositories yet; keeping previous index');
    process.exit(0);
  }
  const data=JSON.stringify(rows);
  if(Buffer.byteLength(data)>4194304)throw Error('Index too large');
  await writeFile(process.argv[2]||'market.json',data);
  console.log(rows.length,'plugins');
}
