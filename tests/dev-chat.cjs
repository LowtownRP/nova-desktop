// Run from the repository root with Node and playwright-core (Chrome).
const {chromium}=require('playwright-core');
const assert=require('node:assert/strict');
const path=require('node:path');
const src=process.argv[2]||'apps/nova-desktop/frontend/index.html';
(async()=>{
 const browser=await chromium.launch({channel:'chrome',headless:true});
 try {
  const page=await browser.newPage({viewport:{width:1366,height:768}});
  page.setDefaultTimeout(10000);
  page.setDefaultNavigationTimeout(40000);
  const errors=[];
  page.on('pageerror',e=>{if(e.message!=='test runtime'){errors.push(e.message); console.error(e.stack)}});
  await page.addInitScript(()=>{
    const handlers={}, calls=[];
    window.events=handlers;
    window.calls=calls;
    window.__TAURI__={event:{listen:(key,handler)=>handlers[key]=handler},core:{
     invoke:async(name,p)=>{
       calls.push([name,p]);
       if(name==='api_create_thread'){await new Promise(r=>setTimeout(r,100)); return {thread:{id:'fil-'+p.mode}}}
       if(name==='api_list_threads')return {threads:[]};
       if(name==='api_list_missions')return {missions:[{project_id:'cham',objective:'Mission cible',status:'completed'},{project_id:'cham2',objective:'Autre projet',status:'failed'}]};
       if(name==='api_activity')return {events:[{kind:'diff',path:'projects/cham2/index.html',summary:'Autre projet'},{kind:'diff',path:'projects/cham/index.html',summary:'Page cible'}]};
       if(name==='api_start_mission')return new Promise(resolve=>window.startDev=()=>resolve({job_id: window._nextJobId || 'dev1'}));
       if(name==='api_get_mission')return window._mockMissionSnapshot || {job_id:p.jobId,status:'running'};
       if(name==='api_stream_chat_assist')return new Promise((resolve,reject)=>{
         window.finishChat=()=>resolve({content:'Réponse **Chat** uniquement',meta:{actual_model:'chat1'}});
         window.stopChat=()=>reject('annulation');
       });
       if(name==='api_stop_chat')window.stopChat();
       if(name==='api_project_preview')return {entry:'index.html',bytes:160,bundled_html:'<head><meta http-equiv="Content-Security-Policy" content="default-src \'none\'; script-src \'unsafe-inline\'"></head><body><script>throw new Error("test runtime")</script></body>'};
       if(name==='get_app_version')return '0.9.1';
       if(name==='load_saved_connection')return {auto_connect_ready:false};
       return {};
     }}};
  });
  await page.goto(require('node:url').pathToFileURL(path.resolve(src)).href);
  await page.click('#btn-close-setup');
  await page.evaluate(()=>byId('project-select').add(new Option('cham','cham')));
  await page.evaluate(()=>Promise.all([loadActivity(),loadMissions()]));
  assert.match(await page.innerText('#tab-diffs'),/Page cible/);
  assert.match(await page.innerText('#jobs-list'),/Mission cible/);
  assert.doesNotMatch(await page.innerText('#jobs-list')+await page.innerText('#tab-diffs'),/Autre projet/);
  const send=async txt=>{await page.fill('#prompt-in',txt);await page.press('#prompt-in','Enter')};
  const ev=async (event,job_id='dev1')=>page.evaluate(({event,job_id})=>events['nova-mission-event']({payload:{job_id,event}}),{event,job_id});
  const switchTo=async mode=>page.click('#btn-app-mode-'+mode);
  const text=async()=>page.innerText('#chat-box');
  await send('Mission privée Dev');
  await ev({type:'orchestrator_step',status:'running',orchestrator_step:{agent:'Coder',role:'coder',status:'running',summary:'Étape 1'}});
  await page.fill('#prompt-in','brouillon Dev');
  await switchTo('chat');
  await page.evaluate(()=>window.startDev());
  assert.equal(await page.inputValue('#prompt-in'),'');
  assert.match(await page.innerText('#parallel'),/Écriture du code/);
  await send('Message privé Chat');
  await page.evaluate(()=>events['nova-chat-delta']({payload:'Bonjour en direct'}));
  await page.waitForFunction(()=>byId('chat-box').innerText.includes('Bonjour en direct'));
  await page.fill('#prompt-in','brouillon chat');
  await ev({type:'result',status:'completed',message:'À ignorer'},'autre-job');
  await ev({type:'preview_ready',status:'running',preview_entry:'index.html'});
  assert.equal(await page.isVisible('#inspector'),false);
  await ev({type:'result',status:'completed',message:'Résultat uniquement Dev'});
  await ev({type:'result',status:'completed',message:'Doublon'});
  assert.doesNotMatch(await text(),/Dev|Doublon|ignorer/);
  await page.click('#parallel-open');
  assert.equal(await page.inputValue('#prompt-in'),'brouillon Dev');
  assert.match(await text(),/Résultat uniquement Dev/);
  assert.doesNotMatch(await text(),/Chat|Doublon|ignorer/);
  assert.equal(await page.isVisible('#preview-frame'),true);
  await page.waitForSelector('#preview-error:visible');
  await page.click('#preview-fix');
  assert.match(await page.inputValue('#prompt-in'),/brouillon Dev[\s\S]+test runtime/);
  assert.equal(await page.evaluate(()=>calls.filter(c=>c[0]==='api_start_mission').length),1);
  await page.evaluate(()=>window.finishChat());
  await page.waitForFunction(()=>!views.chat.busy);
  await switchTo('chat');
  assert.match(await text(),/Réponse Chat uniquement/);
  assert.equal(await page.inputValue('#prompt-in'),'brouillon chat');
  const persisted=await page.evaluate(()=>calls.filter(c=>c[0]==='api_add_thread_message').map(c=>c[1]));
  assert.equal(persisted.length,4);
  for(const p of persisted) assert.equal(p.threadId,p.content.includes('Dev')?'fil-dev':'fil-chat');
  await send('Autre chat');
  await switchTo('dev');
  await send('Suite Dev');
  await page.evaluate(()=>window.startDev());
  const history=await page.evaluate(()=>calls.filter(c=>c[0]==='api_start_mission').at(-1)[1].req.dev_history);
  assert.deepEqual(history,['Mission privée Dev']);
  await switchTo('chat');
  await page.click('#cancel-btn');
  await page.waitForFunction(()=>!views.chat.busy);
  assert(await page.evaluate(()=>views.dev.busy));
  await switchTo('dev');
  await page.click('#cancel-btn');
  await ev({type:'cancelled',status:'cancelled',message:'Arrêt'});
  assert.deepEqual(await page.evaluate(()=>calls.filter(c=>['api_cancel_mission','api_stop_chat'].includes(c[0])).map(c=>c[0])),['api_stop_chat','api_cancel_mission']);
  // v1.4.0 sync checks: live Antigravity feed + SSE disconnect recovery via api_get_mission
  await page.evaluate(()=>{ window._nextJobId='dev-rec'; window._mockMissionSnapshot={job_id:'dev-rec',status:'completed',result:'Récupéré après coupure SSE',actual_model:'nova-coder',cycles_used:1}; });
  await send('Test reprise SSE Dev');
  await page.evaluate(()=>window.startDev());
  await ev({type:'verify',status:'running',message:'cargo test --offline -> exit=0 PASS'},'dev-rec');
  await ev({type:'lesson',status:'running',message:'Leçon enregistrée pour cham'},'dev-rec');
  assert.match(await page.innerText('#chat-box'),/Vérif|Mémoire/i);
  await page.evaluate(()=>events['nova-mission-disconnected']({payload:{job_id:'dev-rec'}}));
  await page.waitForFunction(()=>byId('chat-box').innerText.includes('Récupéré après coupure SSE'), {timeout: 5000});
  // A recovered event stream has no bearing on whether a PC folder is linked.
  assert.equal(await page.innerText('#sb-sync'),'Dossier non lié');
  assert.equal(await page.evaluate(()=>views.dev.busy),false);
  assert.deepEqual(errors,[]);
  console.log('OK · événements précoces, double flux, brouillons, aperçu différé, historique, annulations, déduplication, feed Antigravity & reprise SSE');
 } finally {await browser.close()}
})().catch(err=>{console.error(err);process.exitCode=1})
