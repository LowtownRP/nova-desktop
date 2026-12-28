const assert=require("node:assert/strict");
const {chromium}=require("playwright-core");
const path=require("node:path");
(async()=>{
  const browser=await chromium.launch({channel:"chrome",headless:true});
  try {
    const page=await browser.newPage({viewport:{width:1440,height:900}});
    page.setDefaultTimeout(16000);
    page.setDefaultNavigationTimeout(40000);
    const errors=[];
    page.on("pageerror",err=>errors.push(err.message));
    await page.addInitScript(()=>{
      const queue=window.setTimeout;
      window.setTimeout=(fn,ms,...a)=>ms===3500||ms===15000?0:queue(fn,ms,...a);
      window.state={calls:[],fp:{exists:true,fingerprint:"a",file_count:2},pulled:0,pushed:0,handlers:{}};
      window.__TAURI__={event:{listen:(name,fn)=>state.handlers[name]=fn},core:{invoke:async(name,p)=>{
        state.calls.push(name);
        switch(name){
          case 'get_app_version':return '1.5.2';
          case 'load_saved_connection':return {};
          case 'api_activity':return {events:state.events||[]};
          case 'api_list_missions':return {missions:[{job_id:'t1',project_id:'atelier',objective:'Valider les tests',status:'completed',result:'⚠ Validation incomplète · FAIL'}]};
          case 'api_get_mission':return {job_id:p.jobId,project_id:'atelier',result:'⚠ Validation incomplète · FAIL\n\nGuide [Node.js](https://nodejs.org/api/test.html)',tokens_estimated:624};
          case 'api_get_projects':return {projects:[{name:'atelier'},{name:'projet-b'}]};
          case 'api_start_mission':return {job_id:'dev'};
          case 'fingerprint_local_folder':return {...state.fp};
          case 'sync_project_to_local_folder':
            if(p.pruneLocal)throw Error('prune');
            state.pulled++; state.lastPull=p; return {written_count:1,deleted_count:0};
          case 'import_local_folder':
            if(p.prune)throw Error('prune');
            state.pushed++; state.lastPush=p;
            if(state.fail)throw Error('Conflit · projet');
            if(state.fp.file_count===0 && p.syncDeletes){
              return {imported_count:0,deleted_count:2,wiped_clean:true,project_id:p.projectId};
            }
            return {imported_count:1,deleted_count:0,project_id:p.projectId};
          case 'api_project_preview':return {entry:p.entry,bytes:64,bundled_html:'<p>Preview</p>'};
          case 'serve_nova_preview':
            if(p.entry==='slow.html') return new Promise(resolve=>state.finish=()=>resolve({url:'http://127.0.0.1:1/old',ok:true}));
            return {};
          default:return {};
        }
      }}};
    });
    await page.goto(require("node:url").pathToFileURL(path.resolve("apps/nova-desktop/frontend/index.html")).href);
    await page.click('#btn-close-setup');
    await page.evaluate(async()=>{
      await refreshAll();
      await onProjectChanged();
      byId('conn-dot').className='dot ok';
      saveLinkedFolder('atelier','C:/Exemple/atelier',true,false);
      showLinkState();
    });
    await page.waitForFunction(()=>document.querySelector('.welcome-head')?.innerText.includes('atelier'));
    const snapshot=async n=>{if(process.env.NOVA_SHOTS)await page.screenshot({path:'../../outputs/Nova-'+n+'.png'})};
    await snapshot('Dev');
    const perf=await page.evaluate(async()=>{
      state.events=Array.from({length:44},(_,n)=>({kind:'diff',path:'projects/atelier/a.js',summary:'Version '+(44-n),detail:Array.from({length:801},(_,i)=>(i%2?'-':'+')+'Ligne '+i).join('\n')}));
      await loadActivity();
      return [document.querySelectorAll('#tab-diffs details').length,document.querySelectorAll('#tab-diffs pre').length,document.querySelector('#tab-diffs summary').innerText];
    });
    assert.equal(perf[0],30);assert.equal(perf[1],0);assert.match(perf[2],/Version 44/);
    await page.locator('#tab-diffs summary').first().click();
    await page.waitForSelector('#tab-diffs pre');
    assert.equal(await page.locator('#tab-diffs pre span').count(),500);
    await page.locator('#tab-diffs .more-btn').first().click();
    assert.equal(await page.locator('#tab-diffs pre span').count(),801);
    await page.locator('#tab-diffs summary').first().click();
    await page.waitForFunction(()=>!document.querySelector('#tab-diffs pre'));
    await page.click('.quick-action');
    assert.equal(await page.inputValue('#prompt-in'),'/recette ');
    await page.fill('#prompt-in','');
    await page.click('#btn-app-mode-chat');
    await snapshot('Chat');
    await page.click('#btn-app-mode-dev');
    await page.click('#more-tools summary');
    assert(await page.isVisible('#btn-open-diag'));
    await page.keyboard.press('Escape');
    await page.click('#jobs-list .side-row-title');
    assert.match(await page.innerText('#mission-info'),/624 tokens/);
    assert.equal(await page.locator('#mission-text .doc-link').count(),1);
    await page.click('#mission-info button.ghost');
    await page.click('#btn-open-project-modal');
    await snapshot('Dossiers');
    await page.click('#btn-proj-close');
    for(const [width,height] of [[1024,680],[1280,720],[1920,1080]]){
      await page.setViewportSize({width,height});
      assert.deepEqual(await page.evaluate(()=>['.topbar','.shell','.composer-bar','.welcome-grid','.statusbar'].filter(s=>{
        const el=document.querySelector(s);return el.scrollWidth>el.clientWidth+1;
      })),[]);
      for(const q of ['#btn-send','#btn-model-picker','#btn-app-mode-dev','#btn-local-sync-top']){
        const box=await page.locator(q).boundingBox();assert(box&&box.x>=0&&box.x+box.width<=width&&box.y+box.height<=height,q);
      }
    }
    const poll=fp=>page.evaluate(async fp=>{
      if(fp)state.fp=fp;
      watchRetry.clear();
      await pollLinkedPcFolderMirror();
      return [state.pushed,state.pulled];
    },fp);
    assert.deepEqual(await poll(),[0,0]);
    assert.deepEqual(await poll({exists:false}),[0,0]);
    assert.match(await page.innerText('#sb-sync'),/inaccessible/);
    assert.deepEqual(await poll({exists:true,file_count:0,fingerprint:'empty'}),[0,0]);
    assert.deepEqual(await poll({exists:true,file_count:2,fingerprint:'b'}),[0,0]);
    await page.evaluate(()=>state.fail=true);
    assert.deepEqual(await poll(),[1,0]);
    assert.match(await page.innerText('#sb-sync'),/Conflit/);
    await page.evaluate(()=>state.fail=false);
    assert.deepEqual(await poll(),[2,0]);
    assert.deepEqual(await poll(),[2,0]);
    // Now enable opt-in 3-way delete propagation: 2-tick stable empty folder triggers zero-trace VPS wipe & clears stale Preview!
    await page.evaluate(async()=>{
      saveLinkedFolder('atelier','C:/Exemple/atelier',true,true);
      await loadPreview('index.html');
    });
    assert.ok(await page.evaluate(()=>lastPreviewBundle && lastPreviewBundle.entry==='index.html'));
    assert.deepEqual(await poll({exists:false}),[2,0]);
    assert.match(await page.innerText('#sb-sync'),/inaccessible/);
    assert.deepEqual(await poll({exists:true,file_count:0,fingerprint:'0:empty'}),[2,0]);
    assert.deepEqual(await poll({exists:true,file_count:0,fingerprint:'0:empty'}),[3,0]);
    assert.equal(await page.evaluate(()=>state.lastPush.syncDeletes),true);
    assert.match(await page.innerText('#sb-sync'),/VPS nettoyé/);
    assert.equal(await page.evaluate(()=>lastPreviewBundle),null);
    assert.equal(await page.evaluate(()=>byId('preview-frame').srcdoc),'');
    // Restore files for mission flow checks below
    assert.deepEqual(await poll({exists:true,file_count:2,fingerprint:'b2'}),[3,0]);
    assert.deepEqual(await poll({exists:true,file_count:2,fingerprint:'b2'}),[4,0]);
    const send=async txt=>{
      await page.fill('#prompt-in',txt);
      await page.press('#prompt-in','Enter');
      await page.waitForFunction(()=>activeJobId==='dev' && views.dev.busy);
    };
    const finish=message=>page.evaluate(async message=>{
      receiveMission({job_id:'dev',event:{type:'result',status:'completed',message,cycles_used:1}});
      if(syncInFlight)await syncInFlight.catch(e=>{if(!String(e).includes('pendant la mission'))throw e});
      await new Promise(resolve=>setTimeout(resolve,10));
      return [state.pushed,state.pulled];
    },message);
    await send('/recette jeu mobile');
    assert.deepEqual(await finish('Plan de tests'),[4,0]);
    await send('Vérifie les tests');
    await page.evaluate(()=>receiveMission({job_id:'dev',event:{type:'preview_ready',status:'running'}}));
    assert.deepEqual(await finish('⚠ Validation incomplète · FAIL'),[5,0]);
    await send('Modifie');
    await page.evaluate(()=>state.fp.fingerprint='c');
    assert.deepEqual(await finish('Validé'),[6,0]);
    assert.match(await page.innerText('#sb-sync'),/pendant la mission/);
    await send('Vérifie');
    assert.deepEqual(await finish('Validé'),[7,1]);
    await page.evaluate(()=>{window.slow=loadPreview('slow.html')});
    await page.waitForFunction(()=>!!state.finish);
    await page.evaluate(async()=>{
      byId('project-select').value='projet-b';
      await onProjectChanged();
      state.finish();await window.slow;
    });
    assert.equal(await page.evaluate(()=>lastLocalPreviewUrl),'');
    assert.equal(await page.evaluate(()=>lastPreviewBundle),null);
    assert.deepEqual(errors,[]);
    console.log('OK · raccourcis, mission, 3 tailles, reprise après erreur, conflit, pause, stabilité, aucune purge, copie unique, aperçu obsolète ignoré');
  } finally {await browser.close()}
})().catch(err=>{console.error(err);process.exitCode=1});
