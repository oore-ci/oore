"""Adds synthetic rows for every feature seed.py leaves empty (Crashlytics, stores, releases, testers,
notifications, tokens, secrets, signing, approvals, incidents, webhooks, check runs, ...).

  python3 seed_more.py DB      DB = a database made by seed.py; the daemon must be stopped.

Needs DIR(DB)/.local/share/oore/encryption.key: secrets, service accounts and channel addresses are really
encrypted with it, so the daemon can read them. Run the daemon with OORE_STAND_IN_GOOGLE_APIS /
OORE_STAND_IN_APP_STORE_CONNECT / OORE_STAND_IN_GITHUB_API pointing at a local stand-in (see crates/oore-fakes), never at the real services.
Not forged: signing material (random bytes, encrypted; only names, summaries and expiry dates are real),
artifact files, screenshots in storage. Bearer 'token-api' is an owner's API token limited to 3 apps."""
import sqlite3,sys,os,json,hashlib,random,time,base64,datetime,subprocess
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
db=sys.argv[1]; random.seed(11); d=sqlite3.connect(db); x=d.execute; many=d.executemany; x('PRAGMA synchronous=OFF')
key=open(os.path.join(os.path.dirname(os.path.abspath(db)),'.local/share/oore/encryption.key'),'rb').read()
def enc(s): n=os.urandom(12); return base64.b64encode(n+AESGCM(key).encrypt(n,s.encode(),None)).decode()
H=lambda s:hashlib.sha256(s.encode()).hexdigest(); U=lambda *a:(lambda h:f'{h[:8]}-{h[8:12]}-4{h[13:16]}-a{h[17:20]}-{h[20:32]}')(H('more/'+'/'.join(map(str,a))))
now=int(time.time()); day=86400; far=now+400*day; J=json.dumps
rows=lambda q,*a:x(q,a).fetchall(); col=lambda q,*a:[r[0] for r in x(q,a)]
P=col('SELECT id FROM projects ORDER BY updated_at DESC'); users=rows("SELECT id,email FROM users ORDER BY CAST(substr(oidc_subject,2) AS INTEGER)"); uid=[u[0] for u in users]; owner=uid[0]; dev=uid[10]
pipes={}
for q,p in rows('SELECT id,project_id FROM pipelines ORDER BY name'): pipes.setdefault(p,[]).append(q)
newest=rows("SELECT id,project_id,created_at,version_name,version_code,status,pipeline_id,commit_sha FROM builds ORDER BY created_at DESC LIMIT ?",max(1500,len(P)*30))
ok=[b for b in newest if b[5]=='succeeded']
def ins(t,cols,data):
    data=list(data); n=len(cols.split(','))
    many(f"INSERT OR IGNORE INTO {t}({cols}) VALUES({','.join('?'*n)})",data); print(f'{t:36}{len(data)}')
# --- people: real addresses as trigger actors, pinned apps, preferences
x("UPDATE builds SET trigger_actor=(SELECT email FROM users WHERE id=trigger_actor) WHERE trigger_actor IN (SELECT id FROM users)")
ins('user_favorite_projects','user_id,project_id,created_at',[(u,p,now) for i,u in enumerate(uid[1:60]) for p in random.sample(P,4)]+[(dev,p,now) for p in col('SELECT project_id FROM project_members WHERE user_id=? LIMIT 3',dev)])
pref=J(dict(my_builds='failed',approvals=True,followed_releases=True,email=False,browser=True,weekly_digest=False))
ins('user_notification_preferences','user_id,preferences_json,last_digest_at,updated_at',[(u,pref,now,now) for u in uid[:80]])
# --- secrets, store and Firebase accounts
rsa=subprocess.run(['openssl','genpkey','-algorithm','RSA','-pkeyopt','rsa_keygen_bits:2048'],capture_output=True,text=True).stdout
ec=subprocess.run('openssl ecparam -name prime256v1 -genkey -noout | openssl pkcs8 -topk8 -nocrypt',shell=True,capture_output=True,text=True).stdout
sa=lambda i:J(dict(type='service_account',project_id=f'acme-{i}',private_key_id=f'k{i}',private_key=rsa,client_email=f'oore-{i}@acme-{i}.iam.gserviceaccount.com',client_id=str(i),token_uri='http://127.0.0.1:9549/token'))
SE=[(U('s','sa',i),'instance',None,None,f'PLAY_ACCOUNT_{i}',enc(sa(i)),owner,owner,now,now) for i in range(5)]
SE+=[(U('s','i',i),'instance',None,None,f'SHARED_{i}',enc('value-%d'%i),owner,owner,now,now) for i in range(15)]
SE+=[(U('s',p,i),'project',p,None,f'APP_SECRET_{i}',enc('v'),owner,owner,now,now) for p in P for i in range(8)]
SE+=[(U('s',q,i),'pipeline',p,q,f'PIPE_SECRET_{i}',enc('v'),owner,owner,now,now) for p in P for q in pipes[p] for i in range(2)]
ins('secrets','id,scope,project_id,pipeline_id,name,value_encrypted,created_by,updated_by,created_at,updated_at',SE)
ins('app_store_connect_keys','id,name,key_id,issuer_id,private_key_encrypted,created_by,updated_by,created_at,updated_at',[(U('asc',i),f'Team key {i}',f'KEY{i:07}',U('iss',i),enc(ec),owner,owner,now,now) for i in range(3)])
SC=[]
for i,p in enumerate(P):
    n=int(x("SELECT name FROM projects WHERE id=?",(p,)).fetchone()[0].split()[-1])
    SC+=[(U('sc',p,'g'),p,'google_play',f'PLAY_ACCOUNT_{i%5}',None,f'com.acme.app{n}',owner,owner,now,now),(U('sc',p,'a'),p,'app_store',None,U('asc',i%3),f'com.acme.app{n}',owner,owner,now,now)]
ins('project_store_connections','id,project_id,store,service_account_secret,app_store_connect_key_id,app_identifier,created_by,updated_by,created_at,updated_at',SC)
# --- store vitals
def vital(kind,unit,k):
    pts=[dict(label=(datetime.date.today()-datetime.timedelta(29-i)).isoformat(),value=round(random.random()*k,3),users=random.randint(1000,90000)) for i in range(28)]
    return dict(kind=kind,unit=unit,value=pts[-1]['value'],previous=pts[0]['value'],threshold=1.09,points=pts,measured_through=pts[-1]['label'],over_since=None)
def vitals():
    v=[vital('crash_rate','percent',2),vital('anr_rate','percent',.6)]
    v[0]['versions']=[dict(version_code=1000+i,version_name=f'2.{i}.0',crash_rate=.5,anr_rate=.1,share=.1,users=5000) for i in range(8)]
    return J(v)
issues=lambda:J([dict(kind='crash',cause=f'java.lang.IllegalStateException: view {i}',location=f'com.acme.app.Screen{i}.build',reports=100-i,users=80-i,url=f'https://play.google.com/console/{i}',last_reported_at=now-3600*i) for i in range(10)])
x('DELETE FROM store_app_vitals')
ins('store_app_vitals','project_id,store,app_identifier,pipeline_id,vitals_json,issues_json,refreshed_at,next_refresh_at,checked_at',[(p,s,a,pipes[p][-1],vitals(),issues(),now-600,far,now-600) for (_,p,s,_,_,a,*_) in SC])
# --- Firebase: 2 apps per project, 90 days of 20 versions, 25 issues
ins('project_firebase','project_id,service_account_secret,updated_by,created_at,updated_at',[(p,f'PLAY_ACCOUNT_{i%5}',owner,now,now) for i,p in enumerate(P)])
days=[(datetime.date.today()-datetime.timedelta(i)).isoformat() for i in range(90)]
FA=[];FD=[];CE=[]
fid=lambda i:hashlib.md5(f'crash{i}'.encode()).hexdigest()
def issue(i): return dict(id=fid(i),kind=random.choice(('crash','anr')),title=f'package:app/src/screen_{i}.dart line {i*7}',subtitle='Null check operator used on a null value',devices=900-i*30,events=2000-i*60,first_version=f'2.{i%9}.0 ({i})',last_version='2.19.0 (1019)',last_seen_at=now-i*999,url='https://console.firebase.google.com/x')
for i,p in enumerate(P):
    for pf in('android','ios'):
        app=f'1:{100000+i}:{pf}:{H(p+pf)[:16]}'
        vs=[dict(version_name=f'2.{v}.0',build=str(1000+v),devices=9000-v,crash_free=.995,shares=[],new_issues=[dict(id=fid(k),kind='crash',title='t',subtitle='s',devices=5,url=None,regressed=False) for k in range(3)] if v>16 else None) for v in range(19,-1,-1)]
        FA.append((p,pf,app,J(vs),now-900,far,now-900,J(dict(crash_free_users=.995,days={x_:.99 for x_ in days[:14]},issues=[issue(k) for k in range(25)],non_fatals=[issue(k+50) for k in range(25)]))))
        for dd in days:
            FD.append((p,app,'','',dd,50000)); FD+= [(p,app,f'2.{v}.0',str(1000+v),dd,random.randint(1,9000)) for v in range(20)]
        CE+=[(p,app,fid(k),'ready','anthropic','claude-opus-5-5','The list view reads a disposed controller','cause '*60,J(['step one','step two']),'if (!mounted) return;\n'*4,'high',J(['#0 View.build']),users[0][1],now,now) for k in range(8)]
ins('firebase_apps','project_id,platform,app_id,versions_json,read_at,next_read_at,checked_at,crashes_json',FA)
ins('firebase_days','project_id,app_id,version_name,build,day,users',FD)
ins('crash_explanations','project_id,app_id,crash_id,status,provider,model,summary,cause,fix_steps,example,confidence,relevant_lines,requested_by,requested_at,finished_at',CE)
x("INSERT OR REPLACE INTO ai_settings(id,enabled,provider,model,base_url,api_key_encrypted,api_key_last4,updated_at,explain_crashes) VALUES(1,1,'anthropic','claude-opus-5-5','http://127.0.0.1:9549',?,'abcd',?,1)",(enc('sk-x'),now))
bf=[b for b in newest if b[5]=='failed']
ins('build_explanations','build_id,status,provider,model,summary,cause,fix_steps,category,confidence,relevant_lines,requested_by,requested_at,finished_at',[(b[0],'ready','anthropic','claude-opus-5-5','A test expects true','cause '*50,J(['a','b']),'test','high',J(['Expected true, got false']),users[0][1],now,now) for b in bf])
ins('ai_calls','build_id,source,model,ok,input_tokens,output_tokens,created_at',[(b[0],'manual','claude-opus-5-5',1,3000,400,now-9*day) for b in bf])
# --- environments, freezes, promotions, submission schedules, notes, rehearsal
EN=[(U('env',p,k),p,k,n,i,s,t,1 if t=='production' else 0,owner,owner,now,now) for p in P for i,(k,n,s,t) in enumerate((('internal','Internal','google_play','internal'),('beta','Beta','google_play','beta'),('production','Production','google_play','production'),('testflight','TestFlight','app_store','testflight'),('appstore','App Store','app_store','production')))]
ins('project_environments','id,project_id,env_key,name,position,store,track,approval_required,created_by,updated_by,created_at,updated_at',EN)
ins('environment_approvers','environment_id,user_id,created_at',[(e[0],u,now) for e in EN if e[7] for u in random.sample(uid[1:],3)])
ins('release_freezes','id,project_id,scope,reason,created_by,created_at',[(U('fr',p),p,p,'Holiday freeze',owner,now) for p in P[::5]])
rel=rows("SELECT id,project_id,version_name,created_at,build_id FROM releases ORDER BY created_at DESC LIMIT 600")
ins('submission_schedules','id,release_id,submit_at,status,created_by,created_at,updated_at',[(U('sub',r[0]),r[0],now+day*(i%30+5) if i<60 else r[3],'canceled' if i<60 else 'submitted',owner,now,now) for i,r in enumerate(rel[:300])])
env={(e[1],e[2]):e[0] for e in EN}
ins('environment_promotions','id,project_id,build_id,environment_id,source_release_id,state,requested_by,created_at,updated_at',[(U('pro',r[0]),r[1],r[4],env[(r[1],'production')],r[0],'pending' if i<40 else 'completed',uid[i%100],r[3],r[3]) for i,r in enumerate(rel)])
vn=rows("SELECT DISTINCT project_id,version_name FROM builds WHERE version_name IS NOT NULL")
ins('version_release_notes','project_id,version_name,text,updated_at',[(p,v,'- fixes\n'*12,now) for p,v in vn])
ins('build_rehearsal_checks','build_id,store,position,code,level,title,detail,created_at',[(b[0],s,i,f'c{i}','ok','Signed for release','x',now) for b in ok[:len(P)*3] for s in('google_play','app_store') for i in range(6)])
# --- testers, shares, installs, feedback, download tokens, latest links
G=[U('g',i) for i in range(12)]
ins('tester_groups','id,name,created_by,created_at,updated_at',[(g,f'Testers {i}',owner,now,now) for i,g in enumerate(G)])
ins('tester_group_members','group_id,user_id',[(g,u) for g in G for u in random.sample(uid,30)])
sh=[(U('sh',b[0],i),b[0],random.choice(G),'Please test',owner,b[2]) for b in ok for i in range(2)]
ins('build_shares','id,build_id,group_id,message,sent_by,sent_at',sh)
gm={}
for g,u in rows('SELECT group_id,user_id FROM tester_group_members'): gm.setdefault(g,[]).append(u)
ins('build_share_recipients','share_id,user_id',[(s[0],u) for s in sh for u in gm[s[2]]])
art={}
for a,b in rows("SELECT a.id,a.build_id FROM artifacts a JOIN (SELECT id FROM builds ORDER BY created_at DESC LIMIT ?) n ON n.id=a.build_id",len(newest)): art.setdefault(b,[]).append(a)
ins('artifact_installs','id,artifact_id,build_id,user_id,via,installed_at',[(U('in',b[0],i),random.choice(art[b[0]]),b[0],random.choice(uid),random.choice(('share','install_page','latest')),b[2]+i*600) for b in ok if b[0] in art for i in range(12)])
ins('build_feedback','id,build_id,author_user_id,author_email,message,device,os_version,app_version,artifact_id,created_at',[(U('fb',b[0],i),b[0],*users[(j+i)%120],'The button does nothing when I press it twice.','Pixel 9','Android 16','2.4.0',None,b[2]+900) for j,b in enumerate(ok) for i in range(3)])
ins('artifact_download_tokens','id,artifact_id,token_hash,prefix,created_by,expires_at,created_at',[(U('dl',a,i),a,H(f'dl{a}{i}'),'abc',owner,far,now) for b in ok for a in art.get(b[0],[]) for i in range(2)])
ins('latest_install_links','id,project_id,pipeline_id,branch,platform,token_hash,token_prefix,created_by,created_at',[(U('ll',q,f),p,q,None,f,H(f'll{q}{f}'),'abc',owner,now) for p in P for q in pipes[p] for f in('android','ios')])
ins('build_analyses','build_id,errors,warnings,infos,diagnostics,recorded_at',[(b[0],0,12,30,J([dict(severity='warning',code='unused_import',message='Unused import',file=f'lib/a{i}.dart',line=i+1,column=1) for i in range(42)]),b[2]) for b in newest if b[5] in('succeeded','failed')])
ins('build_test_step_summaries','build_id,step,total,passed,failed,skipped,duration_ms',[(b[0],'test',800,800,0,0,90000) for b in newest if b[5] in('succeeded','failed')])
# --- channels (addresses at the local mock) and deliveries
CH=[(U('ch',i),f'Channel {i}','webhook',1,J(['build.failed']),None if i<3 else P[i%len(P)],enc('http://127.0.0.1:9549/hook'),owner,now,now) for i in range(3+len(P)//5)]
ins('notification_channels','id,name,channel_type,enabled,event_filter_json,project_id,encrypted_url,created_by,created_at,updated_at',CH)
ins('notification_deliveries','id,channel_id,build_id,event_type,event_category,status,attempt_count,created_at,delivered_at',[(U('de',b[0],i),CH[(j+i)%len(CH)][0],b[0],'build.completed','build','delivered',1,b[2],b[2]) for j,b in enumerate(newest) for i in range(2)])
# --- tokens, approval requests, incidents
ab=J(['read','build'])
ins('api_tokens','id,name,token_hash,prefix,created_by,role,created_at,last_used_at,abilities,project_ids',[(U('tok',i),f'CI token {i}',H('token-api') if i==0 else H(f'tok{i}'),'oore_ab',uid[i%100] if i else owner,'developer' if i else 'owner',now,now,ab,J(P[:3]) if i%3==0 else None) for i in range(200)])
ins('approval_requests','id,token_id,token_name,requested_by,ability,gate_json,project_id,summary,method,path,body_hash,status,created_at,expires_at',[(U('ap',i),U('tok',i%200),'CI token',owner if i%2 else dev,'build',J(dict(kind='project',project_id=P[i%len(P)],permission='trigger_build')),P[i%len(P)],'Start a build','POST',f'/v1/projects/{P[i%len(P)]}/builds','x','pending' if i<20 else 'denied',now-i*600,now+day if i<20 else now-i*500) for i in range(600)])
IN=[(U('inc',i),f'k{i}','open' if i<15 else 'resolved','warning','Runner went offline','runner',f'r{i%30}',f'Mac {i%30}','Check the runner','/settings/runners','runners','read',now-i*900,now-i*600,3,None if i<15 else now-i*500,now,now) for i in range(500)]
ins('operator_incidents','id,deduplication_key,status,severity,reason,resource_kind,resource_id,resource_name,repair_action,repair_url,audience_resource,audience_action,first_occurrence_at,latest_occurrence_at,occurrence_count,resolved_at,created_at,updated_at',IN)
ins('operator_incident_notifications','id,incident_id,user_id,created_at',[(U('in',i[0],u),i[0],u,now) for i in IN for u in uid[:4]])
# --- source control: webhooks (12 KB payloads), checks, comments
pay=J(dict(ref='refs/heads/main',pad='x'*12000)); nw=len(newest)
ins('integration_webhooks','id,integration_id,provider_delivery_id,event_type,payload,status,received_at,processed_at,processing_attempts',[(U('wh',i),'i1',f'd{i}','push',pay,'processed',now-i*600,now-i*600,1) for i in range(nw)])
x("CREATE TEMP TABLE w(b TEXT PRIMARY KEY,w TEXT)"); many("INSERT INTO w VALUES(?,?)",[(b[0],U('wh',i)) for i,b in enumerate(newest)]); x("UPDATE builds SET webhook_id=(SELECT w FROM w WHERE b=id) WHERE id IN (SELECT b FROM w) AND trigger_type='webhook'")
ins('scm_check_runs','pipeline_id,commit_sha,platform,external_id,build_id,updated_at',[(b[6],b[7],f,str(i),b[0],now) for i,b in enumerate(newest) for f in('android','ios')])
ins('scm_pr_comments','pipeline_id,repository_full_name,pr_number,external_id,build_id,updated_at',[(b[6],'acme/app',i,str(i),b[0],now) for i,b in enumerate(newest[:2000])])
# --- signing (names and dates only), repository config files, retention, approvals waiting
SI=[(U('si',p,k),p,f'{k} key','android_keystore' if k=='Android' else 'ios_distribution',J(dict(filename='a.p12',team_id='TEAM',expires_at=now+(i%60)*day,profiles=[dict(bundle_id=f'com.acme.app{i}',name='Prod',expires_at=now+(i%60)*day)] if k=='iOS' else [])),enc(J(dict(x='forged'))),owner,owner,now,now) for i,p in enumerate(P) for k in('Android','iOS')]
ins('project_signing_identities','id,project_id,name,kind,summary,material_encrypted,created_by,updated_by,created_at,updated_at',SI)
ins('pipeline_workflow_settings','pipeline_id,workflow,android_identity_id,ios_identity_id,updated_by,updated_at',[(pipes[p][-1],'release',U('si',p,'Android'),U('si',p,'iOS'),owner,now) for p in P])
ins('project_logos','project_id,source,image_key,image,updated_at',[(p,'app',H('logo'+p)[:32],os.urandom(6000),now) for p in P])
ins('project_logo_scans','project_id,scanned_at',[(p,far) for p in P])
ins('web_push_subscriptions','id,user_id,endpoint,p256dh,auth,created_at',[(U('wp',u),u,f'https://push.invalid/{u}','x','y',now) for u in uid[:40]])
qd=col("SELECT id FROM builds WHERE status='queued'"); many("UPDATE builds SET approval_state='pending',approval_requested_at=? WHERE id=?",[(now,q) for q in qd[:4]])
# --- `seed_more.py DB sources`: also a GitHub App key and App Store publishing, so the GETs that call out get that far
if 'sources' in sys.argv:
    pk1=subprocess.run(['openssl','genrsa','-traditional','2048'],capture_output=True,text=True).stdout
    x("UPDATE integrations SET app_id='42',app_slug='oore' WHERE id='i1'"); ins('integration_credentials','id,integration_id,credential_type,encrypted_value,created_at,updated_at',[('ic1','i1','app_private_key',enc(pk1),now,now)])
    ins('pipeline_publish_targets','id,pipeline_id,store,enabled,config,created_at,updated_at',[(U('pt',p),pipes[p][-1],'app_store',1,J(dict(enabled=True,destination='app_store',submit_for_review=True)),now,now) for p in P])
    ins('pipeline_ios_signing_settings','id,pipeline_id,enabled,mode,bundle_ids_json,created_at,updated_at,shared_api_key_id',[(U('is',p),pipes[p][-1],1,'manual','["com.acme.app"]',now,now,U('asc',0)) for p in P])
d.commit(); x('PRAGMA wal_checkpoint(TRUNCATE)')
empty=[n for n in col("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite%'") if not x(f'SELECT 1 FROM "{n}" LIMIT 1').fetchone()]
print('still empty:',*empty); print(os.path.getsize(db)//2**20,'MB')
