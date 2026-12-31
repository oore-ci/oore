"""Seed a synthetic Oore DB. python3 seed.py BASE DST PROJECTS BUILDS FULL_LOG_BUILDS
BASE is the empty database a daemon of this revision made (see README.md).
Sessions: bearer 'session-owner' (owner) and 'session-dev' (developer, member of 10% of the apps)."""
import sqlite3,sys,json,hashlib,time,random,os
base,dst,NP,NB,NL=sys.argv[1],sys.argv[2],*map(int,sys.argv[3:6]); random.seed(7)
for s in('','-wal','-shm'):
    if os.path.exists(dst+s): os.remove(dst+s)
src=sqlite3.connect(base); d=sqlite3.connect(dst); src.backup(d)
d.execute('PRAGMA journal_mode=WAL'); d.execute('PRAGMA synchronous=OFF'); x=d.execute; many=d.executemany
now=int(time.time()); H=lambda s:hashlib.sha256(s.encode()).hexdigest(); U=lambda *a:(lambda h:f'{h[:8]}-{h[8:12]}-4{h[13:16]}-a{h[17:20]}-{h[20:32]}')(H('/'.join(map(str,a))))
x("UPDATE setup_state SET setup_state='ready',owner_email='owner@example.com',owner_oidc_subject='s0',owner_created_at=0,oidc_issuer_url='https://idp.example.com',oidc_client_id='c'")
users=[(U('u',i),'owner@example.com' if i==0 else f'person{i}@example.com',f's{i}',f'Person {i}','owner' if i==0 else 'admin' if i<4 else 'developer',0,0) for i in range(120)]
many("INSERT INTO users(id,email,oidc_subject,display_name,role,created_at,updated_at) VALUES(?,?,?,?,?,?,?)",users)
uid=[u[0] for u in users]
for t,i in(('session-owner',0),('session-dev',10)): x("INSERT INTO sessions VALUES(?,?,?,?)",(H(t),uid[i],now,now+30*86400))
x("INSERT INTO integrations(id,provider,host_url,auth_mode,status,created_by,created_at,updated_at) VALUES('i1','github','https://github.com','github_app','active',?,0,0)",(uid[0],))
x("INSERT INTO integration_installations(id,integration_id,external_id,account_name,created_at,updated_at) VALUES('in1','i1','1','acme',0,0)")
proj=[];pipes=[]
for p in range(NP):
    pid=U('p',p);proj.append(pid)
    x("INSERT INTO integration_repositories(id,installation_id,external_id,full_name,default_branch,created_at,updated_at) VALUES(?,'in1',?,?,'main',0,0)",(U('r',p),str(p),f'acme/app-{p}'))
    x("INSERT INTO projects(id,name,description,repository_id,created_by,created_at,updated_at,default_branch) VALUES(?,?,?,?,?,?,?,'main')",(pid,f'App {p}','A mobile app',U('r',p),uid[0],now-10**7,now-p))
    for k,n in enumerate(('Pull requests','Release')):
        q=U('pl',p,k);pipes.append((pid,q));x("INSERT INTO pipelines(id,project_id,name,created_at,updated_at) VALUES(?,?,?,0,0)",(q,pid,n))
    for m in ({10} if p%10==0 else set())|set(random.sample(range(11,120),6)):
        x("INSERT INTO project_members(id,project_id,user_id,role,created_by,created_at,updated_at) VALUES(?,?,?,'developer',?,0,0)",(U('m',p,m),pid,uid[m],uid[0]))
run=[]
for r in range(30):
    run.append(U('run',r)); x("INSERT INTO runners(id,name,token_hash,status,registered_by,labels,last_heartbeat_at,created_at,updated_at) VALUES(?,?,?,'online',?,'[\"macos\",\"arm64\"]',?,0,0)",(run[-1],f'Mac {r}',H(f'runner-{r}'),uid[0],now))
steps=['checkout','pub get','analyze','test','build ios','build android','sign','upload']
snap=json.dumps({'repository_id':'r','runs_on':['macos'],'workflow':'release','timeout_secs':3600,'steps':[{'name':s,'run':f'flutter {s} --release --flavor prod --dart-define-from-file=config/prod.json'} for s in steps*2]})
nums={};B=[];EV=[];AR=[];SZ=[];RE=[];RH=[];TS=[];TF=[];weights=[1/(1+i)**.7 for i in range(NP)]
pick=random.choices(range(NP),weights,k=NB)
for b in range(NB):
    p=pick[b];pid=proj[p];k=0 if random.random()<.8 else 1;q=U('pl',p,k);n=nums[p]=nums.get(p,0)+1
    t=now-int((NB-b)*(180*86400/NB))
    left=NB-b
    st='running' if left<=12 else 'queued' if left<=20 else random.choices(('succeeded','failed','canceled','timed_out'),(78,16,5,1))[0]
    bid=U('b',b);dur=random.randint(240,1500);done=st not in('running','queued')
    sr=json.dumps([{'name':s,'status':'succeeded' if st!='failed' or i<5 else 'failed','duration_ms':dur*125,'exit_code':0,'started_at':t+i*dur//8,'finished_at':t+(i+1)*dur//8} for i,s in enumerate(steps)]) if done else None
    B.append((bid,pid,q,n,st,random.choice(('webhook','webhook','manual','schedule')),uid[b%120],'refs/heads/main',H(str(b))[:40],random.choice(('main','develop',f'feature/{b%400}')),snap,run[b%30] if st=='running' else None,run[b%30] if st!='queued' else None,t,t+20 if st!='queued' else None,t+dur if done else None,t,t+dur if done else t,sr,(0 if st=='succeeded' else 1) if done else None,f'fix: change number {b}',f'person{b%120}@example.com',f'2.{b//2000}.0',b+1,'[]',st,st))
    prev=None
    for j,s in enumerate(['queued','assigned','running',st] if done else ['queued']+(['assigned','running'] if st=='running' else [])):
        EV.append((U('e',b,j),bid,prev,s,'system',None,t+j*5));prev=s
    if st=='succeeded':
        for ty in('apk','ipa'):
            a=U('a',b,ty);AR.append((a,bid,f'app-release.{ty}',ty,f'builds/{bid}/{a}',60_000_000+b,H(a),json.dumps({'version':'2.0','step':'build'}),t+dur));SZ.append((a,bid,f'app-release.{ty}',ty,60_000_000+b,t+dur))
        if k==1 and random.random()<.6:
            rid=U('rel',b);RE.append((rid,pid,bid,'google_play' if b%2 else 'app_store',random.choice(('internal','production','beta')),f'com.acme.app{p}',f'2.{b//2000}.0',b+1,'complete' if left>50 else 'rolling',1,uid[0],t+dur,t+dur+999,q))
            for j,s in enumerate(('uploading','rolling','complete')): RH.append((U('rh',b,j),rid,uid[0],None,s,t+dur+j*300))
    if k==0 and done:
        TS.append((bid,q,800,798 if st=='failed' else 800,2 if st=='failed' else 0,0,90000,t,t))
        if st=='failed':
            for j in(1,2): TF.append((bid,f'suite::test {b%50}{j}','suite',f'test {b%50}{j}','test','Expected true, got false','trace\n'*20))
cols='id,project_id,pipeline_id,build_number,status,trigger_type,trigger_actor,trigger_ref,commit_sha,branch,config_snapshot,runner_id,ran_on_runner_id,queued_at,started_at,finished_at,created_at,updated_at,step_results,exit_code,commit_title,commit_author,version_name,version_code,changelog,scm_reported_status,notified_status'
many(f"INSERT INTO builds({cols}) VALUES({','.join('?'*27)})",B)
many("INSERT INTO build_events(id,build_id,from_status,to_status,actor,reason,created_at) VALUES(?,?,?,?,?,?,?)",EV)
many("INSERT INTO artifacts(id,build_id,name,artifact_type,file_path,file_size,checksum,metadata,created_at) VALUES(?,?,?,?,?,?,?,?,?)",AR)
many("INSERT INTO build_artifact_sizes(artifact_id,build_id,name,artifact_type,size_bytes,recorded_at) VALUES(?,?,?,?,?,?)",SZ)
many("INSERT INTO releases(id,project_id,build_id,store,track,package_name,version_name,version_code,state,rollout_fraction,created_by,created_at,updated_at,pipeline_id) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",RE)
many("INSERT INTO release_history(id,release_id,actor_id,from_state,to_state,at) VALUES(?,?,?,?,?,?)",RH)
many("INSERT INTO build_test_summaries(build_id,pipeline_id,total,passed,failed,skipped,duration_ms,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?)",TS)
many("INSERT INTO build_test_failures(build_id,test_key,suite,name,step,message,stack_trace) VALUES(?,?,?,?,?,?,?)",TF)
many("INSERT INTO audit_logs(actor_id,action,resource_type,resource_id,details,created_at) VALUES(?,?,?,?,?,?)",((uid[i%120],random.choice(('trigger_build','update_pipeline','sign_in','download_artifact')),'build',U('b',i%NB),'{"name":"x"}',now-(NB*2-i)*30) for i in range(NB*2)))
def logs(b,n):
    bid=U('b',b);per=n//len(steps)
    for i in range(n):
        s=steps[min(i//per,len(steps)-1)]
        c=f'[oore] step {s} started' if i%per==0 else f'{i:05} Compiling package:example_{i%313}/src/widgets/view_{i%977}.dart (cached: false) in {i%97}ms'
        yield U('l',b,i),bid,i,c,'stdout' if i%50 else 'stderr',now-3600 # past the wait before packing
for j in range(NB): 
    n=9990 if j>=NB-NL-20 else 200 if j>=NB-NL*40 else 0
    if n: many("INSERT INTO build_logs(id,build_id,sequence,content,stream,created_at) VALUES(?,?,?,?,?,?)",logs(j,n))
d.commit();x('PRAGMA wal_checkpoint(TRUNCATE)');d.close();print(dst,os.path.getsize(dst)//2**20,'MB')
