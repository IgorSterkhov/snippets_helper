const fieldNames = { title:'Title', name:'Name', content:'Note text', value:'Snippet text', description:'Description',
  links:'Links', obsidian_note:'Obsidian note', folder_uuid:'Folder UUID', is_deleted:'Deleted', is_pinned:'Pinned',
  pinned_sort_order:'Pinned order', created_at:'Created', updated_at:'Updated' };
const make = (tag, text, className) => {
  const e=document.createElement(tag);
  if (text != null) e.textContent=text;
  if (className) e.className=className;
  return e;
};
const action = (text, fn) => { const b=make('button',text); b.type='button'; b.onclick=fn; return b; };
const reason = {not_observed:'Not observed — no server copy was received.',oversize:'Too large to store as a comparison snapshot.',
  not_returned:'Not returned by the server. This is not proof of deletion.',
  unavailable:'This snapshot could not be represented safely.'};

export function renderInspector(root, read, fetchLive, accept, restore) {
  let generation=0, selection=0, last=null, active=null, context=null, writing=false;
  root.classList.add('comparison');
  const notice=make('p','These are saved observations for notes and snippets, not live versions. Opening this window does not sync or choose a version.','comparison-help');
  const list=make('div',null,'comparison-list'), detail=make('section',null,'comparison-detail');
  detail.dataset.conflictDetail=''; detail.setAttribute('aria-live','polite');
  const state=make('p',null,'comparison-help'); state.setAttribute('role','status');
  const more=action('Show older records',()=>load(true));
  const refresh=action('Refresh saved list',()=>load(false));
  const heading=make('header'); heading.append(make('h1','Sync conflicts'),refresh);
  root.replaceChildren(heading,notice,state,list,more,detail);
  async function choose(row,button,before=null) {
    const seq=++selection, epoch=generation;
    active?.removeAttribute('aria-current'); active=button; button.setAttribute('aria-current','true');
    detail.replaceChildren(make('p','Reading saved versions…'));
    try{
      const data=await read({id:row.id,context,...(before==null?{}:{before})});
      if (seq!==selection || epoch!==generation || !root.isConnected) return;
      show(row,button,data,false);
    } catch(err){if(seq===selection && epoch===generation) invalidate(err);}
  }
  function confirmAction(host, label, explanation, marker, callback) {
    const begin=action(label,()=>{
      host.replaceChildren(make('p',explanation,'comparison-help'));
      const yes=action(label,()=>callback(yes)), cancel=action('Cancel',()=>host.replaceChildren(begin));
      yes.dataset.confirm='';host.append(yes,cancel);cancel.focus();
    });
    begin.dataset[marker]='';host.append(begin);
  }
  async function mutate(row,button,operation,message) {
    if(writing)return;
    const seq=++selection,epoch=++generation;writing=true;
    const watching=()=>seq===selection && epoch===generation && root.isConnected;
    detail.replaceChildren(make('p','Checking and saving…','comparison-help'));
    try{
      const result=await operation();
      if(!watching())return;
      const owner=result.context||context;
      await load(false);
      if(!root.isConnected||context!==owner||generation!==epoch+1||selection!==seq+1)return;
      const selected=[...list.children].find(b=>Number(b.dataset.conflictId)===row.id);
      await choose(row,selected||button);
      if(root.isConnected && generation===epoch+1 && selection===seq+2 && context===owner) state.textContent=message;
    }catch(err){
      if(!watching())return;
      if(String(err).includes('Comparison context changed')){invalidate(err);return;}
      await choose(row,button);
      if(root.isConnected && selection===seq+1 && generation===epoch)state.textContent=String(err);
    }finally{writing=false;}
  }
  function show(row,button,data,live) {
      detail.replaceChildren(make('h2',data.label||row.label||data.record_uuid));
      detail.append(make('p',live
        ? 'Fresh comparison · Sync paused. These copies were read for this check. Unsaved editor drafts are not included. Nothing was applied.'
        : data.paused
        ? 'Sync paused for this record. These are the first saved observations. Check current versions before choosing which one to keep.'
        : 'Historical observation. This record is not paused by the conflict inspector.','comparison-help'));
      if (live) {
        const back=action('Show saved observations',()=>choose(row,button));
        back.dataset.showHistory='';detail.append(back);
      } else if(data.paused && fetchLive) {
        detail.append(make('p','Checking may download changes for the whole account. Only this record is shown. No local edits are sent.','comparison-help'));
        const status=make('p','','comparison-help');status.setAttribute('role','status');
        const check=action('Check current versions',async()=>{
          const seq=++selection, epoch=generation;
          check.disabled=true;status.textContent='Checking current versions…';
          const watching=()=>seq===selection && epoch===generation && root.isConnected;
          try{
            const current=await fetchLive({id:row.id,context});
            if(!watching())return;
            if(current.id!==row.id || current.context!==context){invalidate('Comparison context changed; refresh the saved list.');return;}
            show(row,button,current,true);
          }catch(err){
            if(!watching())return;
            if(String(err).includes('Comparison context changed')){invalidate(err);return;}
            status.textContent=String(err)+' Showing saved observations.';check.disabled=false;
          }
        });
        check.dataset.fetchLive='';detail.append(check,status);
      }
      const sides=make('div',null,'comparison-sides');
      const keys=Object.keys(fieldNames).filter(k=>Object.hasOwn(data.local||{},k)||Object.hasOwn(data.remote||{},k));
      for(const [side,title] of [['local',live?'Currently saved locally':'Saved locally'],['remote',live?'Returned by server':'Observed on server']]) {
        const pane=make('section',null,'comparison-side');
        pane.append(make('h3',title),make('p',data[side+'_at']||'','comparison-help'));
        if(live && side==='remote' && data.remote_deleted) pane.append(make('p','Deleted on server.'));
        if (data[side+'_status']!=='saved') pane.append(make('p',reason[data[side+'_status']]||'Snapshot unavailable.'));
        else for(const key of keys){
          const value=data[side]?.[key], sibling=data[side==='local'?'remote':'local'];
          const same=(a,b)=>a===b || (['is_pinned','is_deleted'].includes(key) && [0,1,true,false].includes(a) && [0,1,true,false].includes(b) && Number(a)===Number(b));
          const field=make('div',null,sibling && !same(value,sibling[key])?'comparison-field changed':'comparison-field');
          field.append(make('h4',fieldNames[key]),make('pre',value===undefined?'Not provided':value===null?'None':value===''?'(empty)':String(value)));
          pane.append(field);
        }
        sides.append(pane);
      }
      detail.append(sides);
      if(live && accept) {
        const box=make('section',null,'resolution-action');detail.append(box);
        if(data.proof)confirmAction(box,'Accept server version',
          'Recheck both versions, keep a recovery copy on this computer, and replace the saved local record. No upload or public link change. An open draft is not included.',
          'accept',()=>mutate(row,button,()=>accept({id:row.id,context,proof:data.proof}),
            'Server version accepted. The previous local version is available below.'));
        else box.append(make('p',data.blocked||'This pair cannot be accepted. No change was made.','comparison-help'));
      }
      if(!live && data.archives?.length){
        const box=make('section',null,'resolution-action');box.append(make('h3','Local recovery copies'));detail.insertBefore(box,sides);
        for(const entry of data.archives){
          const item=make('div');box.append(item);
          item.append(make('p',entry.at+(entry.restored?' · A separate copy was already created.':'')));
          if(!entry.restored && restore){
            const host=make('div');item.append(host);
            confirmAction(host,'Restore as separate copy',
              'Create a new, unpublished '+(data.kind==='notes'?'note':'snippet')+' with the old local text. The accepted record stays unchanged. The new copy can sync to your other devices.',
              'restore',()=>mutate(row,button,()=>restore({id:row.id,context,archive:entry.id}),'Separate copy created. The accepted version was not changed.'));
          }
        }
        if(data.archives.length===10)box.append(action('Older recovery copies',()=>choose(row,button,data.archives.at(-1).id)));
      }
  }
  function invalidate(err){
    ++generation;++selection;context=null;active=null;last=null;more.hidden=true;
    list.replaceChildren();detail.replaceChildren();state.textContent=String(err);
  }
  async function load(append) {
    if(!append){++generation;++selection;context=null;list.replaceChildren();detail.replaceChildren();active=null;last=null;}
    const epoch=generation;
    more.hidden=true; state.textContent='Reading saved list…';
    try{
      const page=await read(append?{before:last,context}:{});
      if(epoch!==generation || !root.isConnected) return;
      if(!page.context || (append && context!==page.context))throw Error('Comparison context changed; refresh the saved list.');
      const rows=page.rows;context=page.context;
      for(const row of rows){
        const button=action('',()=>choose(row,button));button.dataset.conflictId=row.id;
        button.append(make('span',row.kind==='notes'?'Note':'Snippet','comparison-kind'),make('span',row.label||row.record_uuid),
          make('span',row.paused?'Paused':'Historical','comparison-kind'));
        list.append(button);last=row.id;
      }
      more.hidden=rows.length<30;
      state.textContent=list.childElementCount?'Select a record to compare its saved versions.':'No recorded conflicts for this account.';
    }catch(err){if(epoch===generation)invalidate(err);}
  }
  load(false);
  let probing=false;
  const timer=setInterval(async()=>{
    if(!context||probing||writing||document.hidden||!root.isConnected)return;
    const epoch=generation;probing=true;
    try{const result=await read({context,probe:true});if(epoch===generation && result.context!==context)invalidate('Account changed. Refresh the saved list.');}
    catch(err){if(epoch===generation)invalidate(err);}
    finally{probing=false;}
  },2000);
  return ()=>{clearInterval(timer);++generation;++selection;root.replaceChildren();};
}

const page=document.getElementById('sync-comparison');
if(page){
  const invoke=cmd=>args=>window.__TAURI__.core.invoke(cmd,args);
  const start=()=>renderInspector(page,invoke('read_sync_comparison'),invoke('fetch_sync_comparison'),
    invoke('accept_sync_comparison'),invoke('restore_sync_comparison'));
  let close=start();
  window.addEventListener('blur',()=>{close();page.textContent='Focus this window to view saved conflicts.';});
  window.addEventListener('focus',()=>{close();close=start();});
}
