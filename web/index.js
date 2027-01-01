function fieldLabel(el){
  const lab=el.labels?.[0],node=lab&&lab.firstChild;
  const t=node&&node.nodeValue?node.nodeValue.trim():'';
  return t||el.dataset.key;
}
const fields=[...document.querySelectorAll('[data-key]')];
const $=id=>document.getElementById(id);
function toast(text,err){const t=$('toast');t.textContent=text;t.className='show'+(err?' err':'');clearTimeout(t._t);t._t=setTimeout(()=>t.className='',4000);}
function fmtSince(iso){if(!iso)return '--';const d=new Date(iso);return '自 '+d.toLocaleTimeString('zh-CN',{hour:'2-digit',minute:'2-digit'});}
async function loadConfig(){
  const auto=document.querySelector('[data-key="autostart"]');
  auto.disabled=auto.indeterminate=true;
  const c=await (await fetch('/api/config',{cache:'no-store'})).json();
  if(c.protocol)setupProtocol(c);
  if(Array.isArray(c.pids)){
    for(const key of hidKeys)$('hid-'+key).value=key==='pids'?c.pids.join(', '):c[key];
    $('hid-fields').disabled=$('hid-save').disabled=false;
    $('hid-msg').textContent='';
  }
  for(const el of fields){
    const k=el.dataset.key;
    if(k==='autostart'){
      const unknown=typeof c[k]!=='boolean';
      el.disabled=el.indeterminate=unknown;
      el.checked=c[k]===true;
      const label=el.labels[0];
      label.title=c.autostart_error||'';
      label.lastChild.textContent=unknown?' 开机自启（状态未知，请刷新重试）':' 开机自启（登录时静默启动）';
    }
    else if(el.type==='checkbox') el.checked=!!c[k];
    else if(el.tagName==='SELECT'){
      // 配置文件里可能是下拉框没有预设的值（如 45s），补一个选项再选中，
      // 否则浏览器会落到第一项，保存时被静默改成 30s
      const v=String(c[k]??'');
      if(v&&![...el.options].some(o=>o.value===v)) el.add(new Option(v+'（当前值）',v));
      el.value=v;
    }
    else el.value=c[k]??'';
  }
  const eff=$('dd-effective');
  if(eff&&c.data_dir_effective) eff.textContent='当前实际：'+c.data_dir_effective;
  refreshOfflineHint();
}
function refreshOfflineHint(){
  const q=k=>document.querySelector('[data-key="'+k+'"]');
  const tick=Number(q('tick_s')&&q('tick_s').value)||60;
  const sleep=Number(q('sleep_s')&&q('sleep_s').value)||60;
  const fails=Math.max(1,Number(q('offline_after_fails')&&q('offline_after_fails').value)||2);
  const probe=Math.min(Math.max(Math.floor(sleep/3),10),Math.max(tick,5));
  const quiet=Math.max(probe*2,30);
  // 从最后一次成功读取算起：首次失败最多要等一个节拍，之后每 probe 秒确认一次
  const lo=Math.max(quiet,tick);
  const hi=lo+(fails-1)*probe;
  const range=hi>lo?(lo+'~'+hi+'s'):(lo+'s');
  const el=$('offline-hint');
  if(el)el.textContent=range+' 判离线 · 快探 '+probe+'s · 休眠 '+sleep+'s 已含在末次读取里';
}
['input','change'].forEach(ev=>document.addEventListener(ev,e=>{
  const k=e.target&&e.target.dataset&&e.target.dataset.key;
  if(k==='tick_s'||k==='sleep_s'||k==='offline_after_fails')refreshOfflineHint();
}));
let insights, batteryStatus;
function renderRuntimeShare(hours){
  const cycle=batteryStatus?.cycle;
  const used=cycle?.online_s;
  const valid=Number.isFinite(used)&&used>=0&&!cycle.pending&&!batteryStatus.charge;
  const total=valid&&Number.isFinite(hours)?hours+used/3600:0;
  const share=total>0?hours/total:null;
  $('runtime-used').textContent=valid?'本轮已在线 '+(used/3600).toFixed(1)+' 小时':'';
  $('runtime-share').textContent=share==null?'—':Math.round(share*100)+'%';
  const water=$('runtime-water');
  water.style.transform='translateY('+(100-(share??0)*100)+'%)';
  water.classList.toggle('active',share>0);
}
function renderEstimate(){
  const info=insights, b=batteryStatus;
  const left=$('remaining'), detail=$('estimate-detail'), rate=$('drain-rate');
  const ready=b&&!b.stale&&b.link?.state==='online'&&b.battery?.level!=null;
  const hours=info?.full_h&&ready&&!b.battery.wired?info.full_h*b.battery.level/100:null;
  renderRuntimeShare(hours);
  detail.textContent=rate.textContent='';
  if(!info){
    left.textContent=info===null?'周期记录读取失败':'计算中…';
    return;
  }
  if(!info.full_h){
    left.textContent='还需 '+(3-info.samples)+' 个有效周期';
    detail.textContent='每次无线使用至少 1 小时，电量下降至少 20 个百分点。';
    return;
  }
  rate.textContent='折算满电 '+info.full_h.toFixed(1)+' 小时 · '+(100/info.full_h).toFixed(2)+'% / 小时';
  if(!ready){
    left.textContent='等待最新无线读数';
  }else if(b.battery.wired){
    left.textContent='拔线后估算';
  }else{
    left.textContent='约 '+hours.toFixed(1)+' 小时';
    detail.textContent=info.daily_h
      ? '按日均 '+info.daily_h.toFixed(1)+' 小时，约可用 '+(hours/info.daily_h).toFixed(1)+' 天'
      : '积累完整使用日后可估算天数';
  }
}
function renderInsights(info){
  insights=info;
  renderEstimate();
  $('sample-count').textContent=info?info.samples+' 个有效周期':'';
  const trend=info?.trend;
  $('health-bars').hidden=!trend;
  $('health-title').textContent=trend?'电池健康趋势 · 折算满电在线时长':'电池健康趋势';
  $('health-progress').hidden=!info||!!trend;
  document.querySelectorAll('.segments i').forEach((el,i)=>el.classList.toggle('done',i<info?.samples));
  if(!trend){
    $('health-change').textContent=info?'还需 '+(6-info.samples)+' 个有效周期':'暂无数据';
    return;
  }
  const change=trend.change_pct;
  $('health-change').textContent=Math.abs(change)<0.05?'与早期持平':
    (change>0?'较早期增加 ':'较早期减少 ')+Math.abs(change).toFixed(1)+'%';
  for(const key of ['early','recent']){
    const hours=trend[key+'_h'];
    $(key+'-hours').textContent=hours.toFixed(1)+' h';
    $(key+'-bar').style.width=100*hours/Math.max(trend.early_h,trend.recent_h)+'%';
  }
}
async function loadStatus(){
  try{
    const r=await fetch('/battery',{cache:'no-store',signal:AbortSignal.timeout?.(5000)});
    const b=await r.json();
    batteryStatus=b;
    renderDiagnosis(b.diagnosis,b.battery?.level);
    renderEstimate();
    const lv=b.battery&&b.battery.level;
    $('level').textContent=lv==null?'--':lv;
    $('bar').style.width=(lv||0)+'%';
    $('bar').style.background=lv==null?'var(--line)':(lv<30?'var(--bad)':lv<60?'var(--orange)':'var(--accent)');
    const st=b.battery&&b.battery.status;
    $('bstate').textContent=st==='wired'?'有线（读数虚高）':st==='discharging'?'无线放电':'未知';
    if(b.diagnosis&&lv!=null)$('bstate').textContent='上次读数，本次读取失败';
    $('mode').textContent=b.device&&b.device.mode==='wired'?'有线':b.device&&b.device.mode==='wireless'?'2.4G 无线':'--';
    $('dev').textContent=b.device&&b.device.pid?('PID '+b.device.pid):'--';
    const up=b.link&&b.link.session_uptime_text;
    $('uptime').textContent=up||'--';
    $('since').textContent=fmtSince(b.link&&b.link.session_start_at);
    const badge=$('badge');
    if(b.link&&b.link.state==='online'){badge.className='badge on';badge.textContent='在线';}
    else{badge.className='badge off';badge.textContent='离线';}
    const cy=b.cycle, ch=b.charge;
    const q={charged:'满电出发',partial:'未充满',estimated:'起点未观测',incomplete:'观测不完整',unknown_end:'结束未知',full:'已充满',charging:'充电中'};
    const cycTitle=(obj)=>{
      const from=new Date(obj.start_at);
      return '质量：'+(q[obj.quality]||obj.quality)
        +'；起点 '+(isNaN(from)?obj.start_at:from.toLocaleString('zh-CN',{hour12:false}))
        +'；失联累计 '+obj.offline_s+' 秒';
    };
    if(ch){
      // 插着线：这张卡显示充电周期——充电时设备被线供着，在线时长应接近墙钟
      $('cycle-k').textContent='充电周期';
      $('cycle').innerHTML=ch.elapsed_text+' <small>已充</small>';
      $('cyc').textContent='在线 '+ch.online_text+(ch.start_level==null?'':' · 起点 '+ch.start_level+'%');
      $('cyc').title=cycTitle(ch);
    }else if(cy){
      $('cycle-k').textContent='放电周期';
      // 主数值是墙钟（含关机/休眠），副标题给"真正在线"的时长，两者差值一眼可见
      $('cycle').innerHTML=cy.elapsed_text+' <small>总时长</small>';
      const live='在线 '+cy.online_text;
      if(cy.pending){
        // 插线瞬间已经切到充电卡，这里只可能是采样还没跟上
        $('cyc').innerHTML='已插线待确认<br>'+live+' · '+cy.start_level+'%→'+(cy.end_level==null?'--':cy.end_level)+'%';
      }else{
        $('cyc').textContent=live+' · 起点 '+(cy.start_level==null?'--':cy.start_level+'%');
      }
      $('cyc').title=cycTitle(cy);
    }else{
      $('cycle-k').textContent='放电周期';
      $('cycle').textContent='--';
      $('cyc').textContent=(b.battery&&b.battery.wired)?'已插线，等采样确认':'当前无进行中周期';
      $('cyc').title='';
    }
  }catch(e){ batteryStatus=null; renderEstimate(); $('badge').className='badge off'; $('badge').textContent='服务不可达'; }
}
// 超时覆盖响应体读取，单次健康检查挂起不影响后续重试。
async function timedJson(url,options,timeout){
  const ctl=new AbortController();
  const guard=setTimeout(()=>ctl.abort(),timeout);
  try{
    const response=await fetch(url,{...options,signal:ctl.signal});
    const data=await response.json();
    return response.ok?data:{ok:false,error:data.error};
  }finally{ clearTimeout(guard); }
}
$('f').addEventListener('submit',async e=>{
  e.preventDefault();
  const body={};
  for(const el of fields){
    const k=el.dataset.key;
    if(k==='autostart'&&el.disabled) continue;
    if(el.type==='checkbox') body[k]=el.checked;
    else if(el.type==='number'||k==='sleep_s'){
      const raw=el.value.trim(),num=Number(raw);
      if(raw===''||!Number.isFinite(num)){
        $('msg').textContent='「'+fieldLabel(el)+'」不能为空，请填数字';
        $('msg').className='msg err';
        el.focus();
        return;
      }
      body[k]=num;
    }
    else body[k]=el.value.trim();
  }
  return saveConfig(body,'');
});

const hidKeys=['vid','pids','usage_page'];
for(const id of ['diagnosis','diagnosis-footer']){
  $(id)?.addEventListener('click',()=>$('diagnosis-dialog').showModal());
}
$('diagnosis-close')?.addEventListener('click',()=>$('diagnosis-dialog').close());

function renderDiagnosis(reason,level){
  const panel=$('diagnosis');
  const info={
    no_match:['未找到匹配的 HID 接口','请检查接收器或 USB 数据线是否插好，再展开下方参数核对设备。'],
    no_valid_reply:['设备未返回有效电量','请先移动鼠标唤醒设备，等待下一次采样。若仍无读数，请检查接收器或 USB 数据线。'],
    open_failed:['无法打开匹配的 HID 接口','已找到接口，请检查设备是否被其他程序占用，或重新连接设备。'],
    enumeration_failed:['无法枚举 HID 接口','请检查系统设备状态，重新连接设备后再试。'],
    read_failed:['HID 接口读写失败','请检查设备连接，等待下一次采样重新连接。']
  }[reason];
  panel.hidden=!info;
  $('diagnosis-title').textContent=info?info[0]:level==null?'等待首次读取结果':'已读到电量 '+level+'%';
  $('diagnosis-help').textContent=info?info[1]:'';
}

$('hid-form')?.addEventListener('submit',e=>{
  e.preventDefault();
  const body={};
  let first;
  $('hid-msg').textContent='';
  for(const key of hidKeys){
    const input=$('hid-'+key), raw=input.value.trim();
    const values=key==='pids'?raw.split(/[,，]/).map(v=>v.trim()):[raw];
    const valid=values.every(v=>/^(?:0x)?[0-9a-f]{1,4}$/i.test(v));
    $('error-'+key).textContent=valid?'':key==='pids'?'请用逗号分隔，每个 PID 填 1 至 4 位十六进制数':'请填 1 至 4 位十六进制数';
    input.setAttribute('aria-invalid',String(!valid));
    if(!valid)first??=input;
    body[key]=key==='pids'?values:raw;
  }
  if(first){first.focus();return;}
  return saveConfig(body,'hid-');
});

let refreshProtocol;
function setupProtocol(c){
  const mode=$('protocol-mode'), editor=$('protocol-json'), group=$('protocol-fields');
  const msg=$('protocol-msg'), save=$('protocol-save'), file=$('protocol-file');
  let tested=null;
  function status(text,error=false){
    msg.textContent=text;
    msg.className=error?'msg err':'msg';
  }
  function update(){
    $('protocol-custom').hidden=mode.value==='atk';
    save.disabled=mode.value==='custom'&&tested!==editor.value;
  }
  function changed(){
    tested=null;
    update();
    status(mode.value==='atk'?'保存并启用后切回 ATK。':'试读成功后可保存。导入和校验不会向设备发送查询。');
  }
  function candidate(){
    if(mode.value==='atk')return 'atk';
    const p=JSON.parse(editor.value);
    if(!p||typeof p!=='object'||Array.isArray(p))throw Error('请提供 JSON 对象');
    if(new Blob([JSON.stringify({protocol:p})]).size>65536)throw Error('配置超过 64 KiB');
    return p;
  }
  async function run(action){
    let protocol;
    try{protocol=candidate();}catch(e){status('配置错误：'+e.message,true);return;}
    group.disabled=true;
    try{
      if(action==='save'){
        if(mode.value==='custom'&&tested!==editor.value)return;
        await saveConfig({protocol},'protocol-');
        return;
      }
      const trial=action==='trial';
      if(trial)tested=null;
      status(trial?'正在试读，等待设备应答…':'正在校验…');
      const suffix=trial?'?instance='+c.instance:'';
      const result=await timedJson('/api/protocol/'+action+suffix,{
        method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(protocol)
      },trial?215000:10000);
      if(!result.ok){
        status(result.error+(trial?'。当前协议未更改，可选择 ATK 后保存。':''),true);
      }else if(trial){
        tested=editor.value;
        status('试读成功，电量 '+result.level+'%（'+(result.wired?'有线':'无线')+'）。未写入记录。');
      }else status('配置校验通过，未访问设备。');
    }catch(e){status('请求失败：'+e.message,true);}
    finally{group.disabled=false;update();}
  }
  mode.value=c.protocol==='atk'?'atk':'custom';
  editor.value=mode.value==='custom'?JSON.stringify(c.protocol,null,2):'';
  function showTarget(){
    $('protocol-target').textContent='当前生效：'+(c.protocol==='atk'?'ATK':'自定义 JSON')+'。试读目标：'+c.hid_target+'。更改 HID 参数后请先保存并重启。';
  }
  showTarget();
  // 重启清空了服务端试读凭据。只刷新生效信息，保留各表单草稿。
  refreshProtocol=async savedProtocol=>{
    tested=null;
    update();
    group.disabled=true;
    try{
      const next=await timedJson('/api/config',{cache:'no-store'},5000);
      if(!next.protocol||!next.instance)throw Error();
      c=next;
      showTarget();
      if(!savedProtocol)status(mode.value==='custom'?'服务已重启，请核对目标后重新试读。':'');
    }catch{
      status('无法确认当前试读目标，请刷新页面。',true);
    }finally{group.disabled=false;}
  };
  $('protocol-example').textContent=c.protocol_example;
  $('protocol-fill').onclick=()=>{editor.value=c.protocol_example;changed();};
  mode.onchange=editor.oninput=changed;
  file.onchange=async()=>{
    const f=file.files[0];
    if(!f)return;
    tested=null;
    update();
    group.disabled=true;
    try{
      if(f.size>65536)throw Error('文件超过 64 KiB');
      editor.value=await f.text();
      changed();
      candidate();
      status('已导入，尚未校验或试读。');
    }catch(e){status('导入错误：'+e.message,true);}
    finally{file.value='';group.disabled=false;}
  };
  for(const action of ['validate','trial','save'])$('protocol-'+action).onclick=()=>run(action);
  status('');
  group.disabled=false;
  update();
}

async function saveConfig(body,prefix){
  const save=$(prefix+'save'), msg=$(prefix+'msg');
  save.disabled=true; msg.textContent='保存中…'; msg.className='msg';
  try{
    const j=await timedJson('/api/config',{
      method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)
    },12000);
    if(!j.ok){ msg.textContent=j.error||'保存失败'; msg.className='msg err'; return; }
    if(!j.restarting){
      // 只改了开机自启：写注册表即生效，不重启
      toast(j.changed?'已保存':'没有需要保存的改动');
      msg.textContent=j.autostart_error||'已生效';
      msg.className=j.autostart_error?'msg err':'msg';
      return;
    }
    if(j.next_url){
      // 端口/监听地址变了：旧地址马上没人听，跨源轮询也过不去，
      // 只能明确告诉用户去哪个新地址（审查 P2-08）
      toast('已保存，等待确认重启');
      msg.innerHTML='设置已保存，请稍后打开 <a href="'+j.next_url+'" target="_blank" rel="noreferrer">'+j.next_url+'</a> 确认服务已启动';
      return;
    }
    toast('已保存，正在重启…');
    msg.textContent='设置已保存，等待服务重启…';
    const deadline=performance.now()+15000;
    while(performance.now()+600<deadline){
      await new Promise(r=>setTimeout(r,600));
      const remaining=deadline-performance.now();
      if(remaining<=0)break;
      try{
        const jh=await timedJson('/health',{cache:'no-store'},Math.min(2000,remaining));
        // 与实际处理保存请求的进程比较，旧实例即使刚启动也不能确认重启。
        const fresh=typeof j.started_unix==='number'&&typeof jh.started_unix==='number'
          &&jh.started_unix!==j.started_unix;
        if(jh.ok&&fresh){
          toast('已重启，设置生效');
          msg.textContent=j.autostart_error?'其他设置已生效。'+j.autostart_error:'已生效';
          if(refreshProtocol)await refreshProtocol(prefix==='protocol-');
          forcePanels=true;
          refreshDashboard(); return;
        }
      }catch(_){}
    }
    toast('服务未在预期时间内恢复，请检查 data/hidread.log',true);
    msg.textContent='设置已保存，尚未确认服务重启，请刷新页面确认';
  }catch(err){
    const timeout=err&&err.name==='AbortError';
    msg.textContent=timeout?'请求超时：设置可能已保存，请刷新页面确认':'请求失败：'+err;
    msg.className='msg err';
  }finally{ save.disabled=false; }
}
// ---------- 缩略图 / 放大 ----------
let lastWeek=null, weekAbort=null;
const WK=['一','二','三','四','五','六','日'];
function fitCanvas(cv,h){
  const d=window.devicePixelRatio||1;
  const w=cv.clientWidth||400, hh=h||cv.clientHeight||150;
  cv.width=Math.round(w*d);cv.height=Math.round(hh*d);
  if(h)cv.style.height=hh+'px';   // 不传高度时交给 CSS 撑满
  const ctx=cv.getContext('2d');ctx.setTransform(d,0,0,d,0,0);
  return {ctx,w,hh};
}
function drawCurveGrid(ctx,W,H,t0,t1){
  const padL=42,padR=14,padT=26,padB=26;
  const x=t=>padL+(t-t0)/((t1-t0)||1)*(W-padL-padR);
  const y=v=>H-padB-(v/100)*(H-padT-padB);
  ctx.strokeStyle=appearance.colors.line;ctx.lineWidth=1;ctx.font='10px system-ui';ctx.textAlign='right';
  for(let v=0;v<=100;v+=25){ctx.beginPath();ctx.moveTo(padL,y(v));ctx.lineTo(W-padR,y(v));ctx.stroke();ctx.fillStyle=appearance.colors.sub;ctx.fillText(v+'%',padL-6,y(v)+3);}
  const span=(t1-t0)/3600;
  let stepH=6, dateLabel=false;
  if(span>48){ stepH=Math.max(24,Math.ceil(span/Math.max(2,Math.floor((W-64)/75))/24)*24); dateLabel=true; }
  else if(span>24){ stepH=12; }
  else if(span<12){ stepH=Math.max(1,Math.ceil(span*60/Math.min(8,Math.max(2,Math.floor((W-64)/65)))))/60; }
  ctx.textAlign='center';
  // 缩放时固定刻度基准，避免起点每移动一天就重排全部标签。
  const anchor=new Date(t1*1000);
  if(dateLabel)anchor.setHours(0,0,0,0);
  const step=stepH*3600;
  const endTick=anchor.getTime()/1000;
  const startT=endTick-Math.floor((endTick-t0)/step)*step;
  for(let t=startT;t<=t1;t+=step){
    const dd=new Date(t*1000);
    ctx.fillStyle=appearance.colors.line;ctx.fillRect(x(t),H-padB,1,4);
    ctx.fillStyle=appearance.colors.sub;
    const date=dayKey(dd);
    const lbl=dateLabel?(span>24*365?date.slice(0,7):date.slice(5)):hhmm(t);
    ctx.fillText(lbl,x(t),H-6);
  }
}

function drawCurve(cv,points,axes,windowData,layer){
  const preview=cv?.id==='curve-thumb';
  const {ctx,w:W,hh:H}=layer||fitCanvas(cv,axes&&!preview?380:0);
  ctx.clearRect(0,0,W,H);
  const padL=axes?42:4,padB=axes?26:4,padT=axes?26:6,padR=axes?14:8;
  const pts=points.filter(hasBatteryReading);
  if(!pts.length&&layer)return;
  if(!pts.length){ctx.fillStyle=appearance.colors.sub;ctx.font='12px system-ui';ctx.textAlign='left';ctx.fillText('暂无数据',padL+4,H/2);return;}
  const t0=windowData?.from_s ?? points[0].t;
  const t1=windowData?.until_s ?? (points[points.length-1].t||t0+1);
  const x=t=>padL+(t-t0)/((t1-t0)||1)*(W-padL-padR);
  const y=v=>H-padB-(v/100)*(H-padT-padB);

  if(axes&&!layer)drawCurveGrid(ctx,W,H,t0,t1);

  drawBatteryTrace(ctx,points,x,y,t1-t0,{compact:preview,markers:!layer});
  if(layer)return;
  cv._curve={points:pts,axes,x,y,W,H};
  cv.timeAt=px=>Math.floor(t0+(px-padL)/(W-padL-padR)*(t1-t0));
  if(axes&&!preview)mountCurveHover(cv);
}
function mountCurveHover(cv){
  const host=cv.parentElement;
  if(getComputedStyle(host).position==='static')host.style.position='relative';
  // 关键：每次挂载先清掉旧的覆盖层与浮层，否则重绘一次就多叠一个
  host.querySelectorAll('.curve-ov,.curve-tip').forEach(n=>n.remove());

  const ov=document.createElement('canvas');
  ov.className='curve-ov';
  ov.style.cssText='position:absolute;pointer-events:none;z-index:4';
  host.appendChild(ov);
  const tip=document.createElement('div');
  tip.className='heat-tip curve-tip';
  tip.style.display='none';
  host.appendChild(tip);

  const dpr=window.devicePixelRatio||1;
  const w=cv.offsetWidth,h=cv.offsetHeight;
  ov.style.left=cv.offsetLeft+'px';
  ov.style.top=cv.offsetTop+'px';
  ov.style.width=w+'px';
  ov.style.height=h+'px';
  ov.width=Math.round(w*dpr);
  ov.height=Math.round(h*dpr);
  const octx=ov.getContext('2d');
  octx.setTransform(dpr,0,0,dpr,0,0);

  cv.onmousemove=e=>{
    const d=cv._curve;
    if(!d)return;
    const r=cv.getBoundingClientRect();
    const mx=e.clientX-r.left;
    let best=null,bd=1e9;
    for(const p of d.points){
      const dd=Math.abs(d.x(p.t)-mx);
      if(dd<bd){bd=dd;best=p;}
    }
    octx.clearRect(0,0,w,h);
    if(!best||bd>60){tip.style.display='none';return;}
    const px=d.x(best.t),py=d.y(best.level);
    octx.setLineDash([3,3]);octx.strokeStyle=appearance.colors.sub;octx.lineWidth=1;
    octx.beginPath();octx.moveTo(px,10);octx.lineTo(px,h-24);octx.stroke();octx.setLineDash([]);
    octx.beginPath();octx.arc(px,py,4.5,0,Math.PI*2);octx.fillStyle=batteryColor(best);octx.fill();
    octx.lineWidth=2;octx.strokeStyle=appearance.colors.contrast;octx.stroke();
    tip.innerHTML=best.at.replace('T',' ').slice(0,16)+' · <b>'+best.level+'%</b> '+(best.wired?'有线':'无线');
    placeTip(tip,host,cv.offsetLeft+px,cv.offsetTop+py-8);
  };
  cv.onmouseleave=()=>{
    octx.clearRect(0,0,w,h);
    tip.style.display='none';
  };
}
function rrect(ctx,x,y,w,h,r){
  ctx.beginPath();
  if(ctx.roundRect)ctx.roundRect(x,y,w,h,r);
  else{ctx.moveTo(x+r,y);ctx.arcTo(x+w,y,x+w,y+h,r);ctx.arcTo(x+w,y+h,x,y+h,r);ctx.arcTo(x,y+h,x,y,r);ctx.arcTo(x,y,x+w,y,r);}
  ctx.fill();
}
function placeTip(tip,host,x,y){
  tip.style.display='block';
  const tw=tip.offsetWidth,th=tip.offsetHeight;
  const hw=host.clientWidth||600;
  // 以鼠标为中心，但不能让左/右半边出界
  const left=Math.max(tw/2+4,Math.min(hw-tw/2-4,x));
  const top=Math.max(th*1.15+2,y);   // 浮层以底边定位，别让它顶出画布
  tip.style.left=left+'px';
  tip.style.top=top+'px';
}
// 业务日偏移（小时，映射到统一的 24 小时轴）。
// 1) 以该列自己的 04:00 为原点：旧写法把 04:00 一律映射成 0，上一列
//    "03:30→04:00"的终点被画回顶端，半小时色块缩成 3 像素（审查 P2-10）。
// 2) 用这一天真实长度归一化：夏令时切换日是 23/25 小时，固定除以 3600
//    会把多出来的那小时挤到轴末端甚至截掉（审查 P2-10 第二轮）。
function segOff(day,ts){
  const t=new Date(day.date+'T04:00:00').getTime()/1000;
  const spanSec=day.span_s||86400;
  return (ts-t)/spanSec*24;
}
function hourLabel(off){return String((4+off)%24).padStart(2,'0')+':00';}
function hhmm(t){const d=new Date(t*1000);return String(d.getHours()).padStart(2,'0')+':'+String(d.getMinutes()).padStart(2,'0');}

// 日历周视图：7 列＝周一到周日，纵轴＝自学习出来的活跃时段，色块＝一次在线区间
function drawWeek(cv,week,height){
  const dpr=window.devicePixelRatio||1;
  const W=cv.clientWidth||700,H=height;
  cv.width=Math.round(W*dpr);cv.height=Math.round(H*dpr);cv.style.height=H+'px';
  const ctx=cv.getContext('2d');ctx.setTransform(dpr,0,0,dpr,0,0);
  ctx.clearRect(0,0,W,H);

  const padL=42,padR=10,padT=34,padB=8;
  const from=week.range.from,to=week.range.to,span=Math.max(1,to-from);
  const colW=(W-padL-padR)/7,plotH=H-padT-padB;
  // 每列用自己的业务日起点换算纵坐标：跨 04:00 的区间终点才不会绕回顶端
  // 纵坐标先夹到本列的可视时段 [from,to]：色块可以画到轴线末端，但不会溢到刻度外
  const offOf=(day,ts)=>Math.min(to,Math.max(from,segOff(day,ts)));
  const yOf=(day,ts)=>padT+(offOf(day,ts)-from)/span*plotH;
  const todayIdx=week.days.findIndex(d=>d.date===week.today);

  // 今天列底色
  if(todayIdx>=0){
    ctx.fillStyle='rgba('+appearance.colors.rgb+',.045)';
    ctx.fillRect(padL+todayIdx*colW,padT,colW,plotH);
  }

  // 横向网格 + 右侧时间刻度
  const step=span>14?2:1;
  ctx.font='10px system-ui';ctx.textBaseline='middle';ctx.textAlign='right';
  for(let h=from;h<=to;h+=step){
    const yy=padT+(h-from)/span*plotH;
    ctx.strokeStyle=h%6===0?appearance.colors.line:appearance.colors.faint;
    ctx.beginPath();ctx.moveTo(padL,yy);ctx.lineTo(W-padR,yy);ctx.stroke();
    ctx.fillStyle=appearance.colors.sub;
    ctx.fillText(hourLabel(h),padL-7,yy);
  }
  // 每天分隔线
  for(let i=0;i<=7;i++){
    ctx.strokeStyle=appearance.colors.line;
    ctx.beginPath();ctx.moveTo(padL+i*colW,padT);ctx.lineTo(padL+i*colW,H-padB);ctx.stroke();
  }

  // 表头：星期 + 日期，今天用蓝底胶囊
  week.days.forEach((d,i)=>{
    const cx=padL+i*colW+colW/2, dayNum=Number(d.date.slice(8,10));
    ctx.textAlign='center';
    if(i===todayIdx){
      ctx.fillStyle=appearance.colors.accent;
      rrect(ctx,cx-13,6,26,32,9);
      ctx.fillStyle=appearance.colors.contrast;
      ctx.font='10px system-ui';
      ctx.fillText(WK[i],cx,16);
      ctx.font='11px 600 system-ui';
      ctx.fillText(String(dayNum),cx,29);
    }else{
      ctx.fillStyle=appearance.colors.sub;ctx.font='10px system-ui';
      ctx.fillText(WK[i],cx,12);
      ctx.fillStyle=appearance.colors.sub;ctx.font='11px system-ui';
      ctx.fillText(String(dayNum),cx,25);
    }
  });

  // 事件块
  const blocks=[];
  week.days.forEach((d,i)=>{
    const x=padL+i*colW+3, w=Math.max(2,colW-6);
    for(const seg of d.segments){
      const y1=yOf(d,seg[0]),y2=yOf(d,seg[1]),bh=Math.max(3,y2-y1);
      ctx.fillStyle=i===todayIdx?'rgba('+appearance.colors.rgb+',.5)':'rgba('+appearance.colors.rgb+',.28)';
      rrect(ctx,x,y1,w,bh,Math.min(3,w/4));
      blocks.push({x:x,y:y1,w:w,h:bh,day:d.date,s:seg[0],e:seg[1]});
    }
  });

  // 当前时间线
  if(todayIdx>=0){
    const nh=segOff(week.days[todayIdx],Date.now()/1000);  // 今天这一列自己的坐标
    if(nh>=from&&nh<=to){
      const yy=padT+(nh-from)/span*plotH;
      ctx.strokeStyle=appearance.colors.red;ctx.lineWidth=1.5;
      ctx.beginPath();ctx.moveTo(padL+todayIdx*colW,yy);ctx.lineTo(padL+(todayIdx+1)*colW,yy);ctx.stroke();
      ctx.fillStyle=appearance.colors.red;
      ctx.beginPath();ctx.arc(padL+todayIdx*colW-1,yy,2.5,0,Math.PI*2);ctx.fill();
    }
  }
  ctx.lineWidth=1;
  cv._wkBlocks=blocks;
}
// 多日宽视图：左侧固定时间轴 + 右侧横向拖动
function drawWeekWide(host,week,previous){
  const axis=host.querySelector('#week-axis');
  const cv=host.querySelector('#week-big');
  const sc=host.querySelector('#week-scroll');
  // 高度跟着窗口走：大屏更长，小屏不溢出
  const height=Math.min(740,Math.max(340,window.innerHeight*0.88-244));
  const dpr=window.devicePixelRatio||1;
  const cols=week.days.length;
  // 获取右侧滚动容器的宽度（如果没有，则用总宽减去左侧时间轴的 42px）
  const availW = sc.clientWidth || (host.clientWidth - 42);
  // 最小列宽 34px，如果空间足够则自动拉宽填满
  const colW = Math.max(34, availW / cols);
  const W = cols * colW;
  // 在月长变化时预留横向滚动条的位置，保持图表垂直位置不变。
  sc.style.minHeight=height+8+'px';
  axis.width=Math.round(42*dpr);axis.height=Math.round(height*dpr);
  axis.style.height=height+'px';
  cv.width=Math.round(W*dpr);cv.height=Math.round(height*dpr);
  cv.style.width=W+'px';cv.style.height=height+'px';
  if(previous)sc.scrollLeft=sc.scrollWidth;
  const ax=axis.getContext('2d'),ctx=cv.getContext('2d');
  ax.setTransform(dpr,0,0,dpr,0,0);
  ctx.setTransform(dpr,0,0,dpr,0,0);
  const target={...week.range,colW,days:week.days,start:week.days[0].date,offset:0};
  const draw=view=>{
    cv.weekView=view;
    drawWeekFrame(ax,ctx,W,height,view,week.today);
  };
  cv.columnWidth=colW;
  mountWeekWideHover(host,cv);
  if(!previous||reducedMotion.matches){
    draw(target);
    return;
  }
  // 按业务日合并两段日期，在同一个滚动视口内插值列宽和起点。
  const dates=new Map([...previous.days,...week.days].map(d=>[d.date,d]));
  const days=Array.from(dates.values()).sort((a,b)=>a.date.localeCompare(b.date));
  const start=days[0].date;
  const x0=previous.offset+sc.scrollLeft+(dayCount(previous.start,start)-1)*previous.colW;
  const x1=(dayCount(target.start,start)-1)*colW;
  const mix=(a,b,p)=>a+(b-a)*p;
  sc.inert=true;
  return animateTimeline(p=>{
    draw({days,start,offset:mix(x0,x1,p),colW:mix(previous.colW,colW,p),
      from:mix(previous.from,target.from,p),to:mix(previous.to,target.to,p)});
  },()=>{sc.inert=false;draw(target);});
}

function drawWeekFrame(ax,ctx,W,height,view,today){
  const {days,start,offset,colW,from,to}=view;
  const padT=46,padB=10,plotH=height-padT-padB,span=Math.max(1,to-from);
  ax.clearRect(0,0,42,height);
  ctx.clearRect(0,0,W,height);
  ax.font='10px system-ui';ax.textBaseline='middle';ax.textAlign='right';
  const step=span>14?2:1;
  const positions=days.map(d=>offset+(dayCount(start,d.date)-1)*colW);
  const todayIdx=days.findIndex(d=>d.date===today);
  if(todayIdx>=0){ctx.fillStyle='rgba('+appearance.colors.rgb+',.06)';ctx.fillRect(positions[todayIdx],padT,colW,plotH);}

  for(let h=Math.ceil(from/step)*step;h<=to;h+=step){
    const yy=padT+(h-from)/span*plotH;
    ax.fillStyle=appearance.colors.sub;
    ax.fillText(hourLabel(h),36,yy);
    ctx.strokeStyle=h%6===0?appearance.colors.line:appearance.colors.faint;
    ctx.beginPath();ctx.moveTo(0,yy);ctx.lineTo(W,yy);ctx.stroke();
  }

  days.forEach((d,i)=>{
    const x=positions[i];
    ctx.strokeStyle=appearance.colors.line;
    ctx.beginPath();ctx.moveTo(x,padT);ctx.lineTo(x,height-padB);ctx.stroke();
    const cx=x+colW/2, dayNum=Number(d.date.slice(8,10));
    const wd=new Date(d.date+'T00:00:00').getDay();
    const wk='日一二三四五六'[wd];
    ctx.textAlign='center';
    if(i===todayIdx){
      ctx.fillStyle=appearance.colors.accent;rrect(ctx,cx-13,6,26,34,9);
      ctx.fillStyle=appearance.colors.contrast;ctx.font='10px system-ui';ctx.fillText(wk,cx,19);
      ctx.font='12px 600 system-ui';ctx.fillText(String(dayNum),cx,33);
    }else{
      ctx.fillStyle=appearance.colors.sub;ctx.font='10px system-ui';ctx.fillText(wk,cx,18);
      ctx.fillStyle=appearance.colors.sub;ctx.font='12px system-ui';ctx.fillText(String(dayNum),cx,32);
    }
  });

  const blocks=[];
  days.forEach((d,i)=>{
    const x=positions[i]+2,w=colW-4;
    for(const seg of d.segments){
      const o1=Math.max(from,segOff(d,seg[0]));
      const o2=Math.min(to,segOff(d,seg[1]));
      if(o2<=o1)continue;
      const y1=padT+(o1-from)/span*plotH;
      const y2=padT+(o2-from)/span*plotH;
      const bh=Math.max(3,y2-y1);
      ctx.fillStyle=i===todayIdx?'rgba('+appearance.colors.rgb+',.5)':'rgba('+appearance.colors.rgb+',.3)';
      rrect(ctx,x,y1,w,bh,2);
      blocks.push({x:x,y:y1,w:w,h:bh,day:d.date,s:seg[0],e:seg[1]});
    }
  });

  if(todayIdx>=0){
    const nh=segOff(days[todayIdx],Date.now()/1000);
    if(nh>=from&&nh<=to){
      const yy=padT+(nh-from)/span*plotH;
      ctx.strokeStyle=appearance.colors.red;ctx.lineWidth=1.5;
      ctx.beginPath();ctx.moveTo(positions[todayIdx],yy);ctx.lineTo(positions[todayIdx]+colW,yy);ctx.stroke();
      ctx.fillStyle=appearance.colors.red;ctx.beginPath();ctx.arc(positions[todayIdx]-2,yy,2.5,0,Math.PI*2);ctx.fill();
    }
  }
  ctx.lineWidth=1;
  ctx.canvas._wkBlocks=blocks;
}
function mountWeekWideHover(host,cv){
  const sc=host.querySelector('#week-scroll');
  // 两类浮层都要清：只清 .curve-tip 的话，每次重绘都会多叠一个 .heat-tip
  host.querySelectorAll('.curve-tip,.heat-tip').forEach(n=>n.remove());
  const tip=document.createElement('div');tip.className='heat-tip';tip.style.display='none';
  host.appendChild(tip);

  cv.onmousemove=e=>{
    const r=cv.getBoundingClientRect(),hr=host.getBoundingClientRect();
    const mx=e.clientX-r.left,my=e.clientY-r.top;
    const b=(cv._wkBlocks||[]).find(b=>mx>=b.x&&mx<=b.x+b.w&&my>=b.y-2&&my<=b.y+b.h+2);
    if(!b){tip.style.display='none';return;}
    tip.innerHTML=b.day.slice(5)+' '+hhmm(b.s)+'–'+hhmm(b.e)+' · <b>'+fmtDur(b.e-b.s)+'</b>';
    placeTip(tip,host,r.left-hr.left+mx,r.top-hr.top+my-10);
  };
  cv.onmouseleave=()=>{tip.style.display='none';};

  // 按住拖动 / 滚轮横向滚动；用 AbortController 统一摘除，避免弹窗关掉后还挂在 document 上
  if(weekAbort)weekAbort.abort();
  weekAbort=new AbortController();
  let down=false,sx=0,sl=0;
  sc.onmousedown=e=>{down=true;sx=e.clientX;sl=sc.scrollLeft;sc.classList.add('dragging');e.preventDefault();};
  document.addEventListener('mouseup',()=>{down=false;sc.classList.remove('dragging');},{signal:weekAbort.signal});
  document.addEventListener('mousemove',e=>{if(down)sc.scrollLeft=sl-(e.clientX-sx);},{signal:weekAbort.signal});
  sc.onwheel=e=>{
    if(e.deltaY&&!e.deltaX && sc.scrollWidth>sc.clientWidth){
      sc.scrollLeft+=e.deltaY;e.preventDefault();
    }
  };
}
function fitOn(cv,fn){
  cv.redrawTheme=fn;
  if(cv._ro)cv._ro.disconnect();
  let timer=null;
  cv._ro=new ResizeObserver(()=>{clearTimeout(timer);timer=setTimeout(()=>{try{fn()}catch(_){}},120);});
  cv._ro.observe(cv);
}

function renderDaily(tbody,days,full,openDay){
  const peak=Math.max(1,...days.map(d=>d.online_s));
  tbody.innerHTML=days.map(d=>{
    const date='<button type="button" class="day-link" aria-label="查看 '+d.date+' 详情">'+(full?d.date:d.date.slice(5))+'</button>';
    const online='<td class="n"><span class="daily-meter" style="--used:'+100*d.online_s/peak+'%">'+d.online_text+'</span></td>';
    const usage=online+'<td class="n">'+(d.first_wake||'—')+'</td><td class="n">'+(d.last_sleep||'—')+'</td>';
    const level=d.level.min==null?'—':d.level.min===d.level.max?d.level.min+'%':d.level.min+'–'+d.level.max+'%';
    const duration=s=>s>=60?fmtDur(s):s?s+'s':'—';
    return '<tr data-day="'+d.date+'"><td>'+date+'</td>'
      +(full?'<td class="n">'+d.sessions+'</td>':'')+usage
      +(full?'<td class="n">'+duration(d.longest_s)+'</td><td class="n">'+level+'</td><td class="n">'+duration(d.wired_s)+'</td>':'')
      +'</tr>';
  }).join('');
  tbody.onclick=e=>{
    const row=e.target.closest('tr[data-day]');
    if(row)openDay(row.dataset.day);
  };
}
function fmtDur(s){s=Math.round(s);let h=Math.floor(s/3600),m=Math.round((s%3600)/60);if(m===60){h++;m=0;}return h?h+'h'+String(m).padStart(2,'0')+'m':m+'m';}
// 周期记录：放电 / 充电混排，接口已按结束时间倒序
const QL={charged_estimated:'满电估算',charged:'满电出发',partial:'未充满',estimated:'起点估算',incomplete:'观测不完整',unknown_end:'结束未知',full:'已充满',charging:'充电中',backfill:'历史回填'};
function fmtMDT(iso,year=false){
  if(!iso)return '--';
  const d=new Date(iso);
  if(isNaN(d))return '—';
  const p=n=>String(n).padStart(2,'0');
  return (year?d.getFullYear()+'-':'')+p(d.getMonth()+1)+'-'+p(d.getDate())+' '+p(d.getHours())+':'+p(d.getMinutes());
}
function cycleRow(c,withId){
  const lv=v=>v==null?'—':v+'%';
  const kind=c.kind==='charge'?'<span class="tag c">充电</span>':'<span class="tag d">放电</span>';
  const q=Object.hasOwn(QL,c.quality)?QL[c.quality]:'其他';
  // 编号是 cycles.csv 的 cycle_id，不是行号：筛选时也不会重排
  const idx=withId?'<td class="n"><button class="day-link">#'+c.cycle_id+'</button></td>':'';
  // 电量列的空值不是漏数据：起点空=插线前没有无线读数，终点空=失联收尾
  let tip='';
  if(c.start_level==null)tip+='起点电量未观测（插线前没有无线读数）；';
  if(c.end_level==null)tip+='结束电量未知（失联收尾）；';
  const lvCell='<td class="n"'+(tip?' title="'+tip+'"':'')+'>'+lv(c.start_level)+'→'+lv(c.end_level)+'</td>';
  return '<tr data-cycle="'+c.cycle_id+'" title="周期 #'+c.cycle_id+' · '+q+'">'+idx+'<td>'+kind+'</td>'
    +'<td class="n">'+fmtMDT(c.start_at,withId)+'</td>'
    +'<td class="n">'+fmtMDT(c.end_at,withId)+'</td>'
    +'<td class="n">'+c.duration_text+'</td>'
    +'<td class="n">'+c.online_text+'</td>'
    +lvCell
    +'<td>'+q+'</td></tr>';
}
function renderCycles(tbody,rows,withId,open){
  const empty='<tr><td colspan="'+(withId?8:7)+'" style="color:var(--sub)">暂无匹配的周期记录</td></tr>';
  tbody.innerHTML=rows.length?rows.map(r=>cycleRow(r,withId)).join(''):empty;
  tbody.onclick=e=>{
    const tr=e.target.closest('[data-cycle]');
    if(tr)open(rows[tr.sectionRowIndex]);
  };
}
function cycleSummary(st){
  if(!st)return '还没有满电出发的放电周期，平均续航暂不可算';
  return '满电出发平均 '+st.avg_duration_text+' · 最佳 '+st.best+' · 最差 '+st.worst+'（最近 '+st.count+' 个）';
}
async function loadPanels(){
  try{
    const signal=AbortSignal.timeout?.(30000);
    const get=async url=>{
      const r=await fetch(url,{cache:'no-store',signal});
      if(!r.ok)throw new Error(url+' HTTP '+r.status);
      return r.json();
    };
    const [h,d,w,cy]=await Promise.all([
      get('/history?hours=168&max=2500'),
      get('/daily?days=7'),
      get('/week'),
      // 单独兜底：周期接口挂了不该让曲线和时段一起白屏
      get('/cycles?limit=10').catch(()=>null)
    ]);
    renderInsights(cy?.insights ?? null);
    $('backup-status').textContent=cy?.backup_status || '暂时无法读取备份状态';
    const dailyCache=d.days.slice().reverse();
    const thumb=$('curve-thumb');
    const bounds={from_s:Date.parse(h.from)/1000,until_s:Date.parse(h.to)/1000};
    $('curve-sum').textContent=h.stats.min==null?'暂无电量记录':
      '最低 '+h.stats.min+'% · 最高 '+h.stats.max+'% · 绿色为有线，虚线表示缺少采样';
    const draw=()=>drawCurve(thumb,h.points,true,bounds);
    draw();
    fitOn(thumb,draw);
    renderDaily($('daily-body'),dailyCache,false,date=>openExplorer('daily','7',date));
    lastWeek=w;
    drawWeek($('week-thumb'),w,280);
    fitOn($('week-thumb'),()=>{if(lastWeek)drawWeek($('week-thumb'),lastWeek,280);});
    $('week-sum').textContent='本周合计 '+fmtDur(w.total_s)+' · 每天平均 '+fmtDur(weekAverage(w))
      +' · 时间轴 '+hourLabel(w.range.from)+'–'+hourLabel(w.range.to)+'（按本周记录）';
    if(cy){
      const cycleRows=cy.history||[];
      renderCycles($('cycle-body'),cycleRows.slice(0,10),false,openCycles);
      $('cycle-sum').textContent=cycleSummary(cy.stats);
    }else{
      $('cycle-sum').textContent='周期记录读取失败';
    }
    return !!cy;
  }catch(e){ return false; }
}

// 状态每 5 秒更新。连接、周期或业务日切换时立即刷新历史，平时按采样刷新。
let lastSample,lastView,lastRefresh=0,refreshing=false,loadingPanels=false,forcePanels=true;
async function refreshDashboard(){
  if(document.hidden||refreshing)return;
  refreshing=true;
  try{
    await loadStatus();
  }finally{ refreshing=false; }
  if(document.hidden||loadingPanels)return;
  const b=batteryStatus, now=Date.now();
  const view=[businessKey(new Date(now)),b?.link?.state,b?.charge?.start_at,
    b?.cycle?.start_at,b?.cycle?.pending,b?.cycle?.quality].join('|');
  // 备份状态和滚动窗口不依赖新采样，前台最多等待 5 分钟。
  const age=now-lastRefresh;
  if(!forcePanels&&view===lastView&&age>=0&&age<300000&&
    (age<60000||b?.updated_at===lastSample))return;
  forcePanels=false;
  lastRefresh=now;
  lastView=view;
  loadingPanels=true;
  try{
    lastSample=await loadPanels()?b?.updated_at:Symbol('retry');
  }finally{ loadingPanels=false; }
}
const modal=$('modal'),modalBox=modal.querySelector('.modal-box');
const reducedMotion=matchMedia('(prefers-reduced-motion: reduce)');
let modalVersion=0,modalPanel,modalMotion,modalResize;

function animateModalHeight(from){
  modalResize?.cancel();
  const to=modalBox.offsetHeight;
  if(Math.abs(from-to)>2&&!reducedMotion.matches){
    modalResize=modalBox.animate([{height:from+'px',overflow:'clip'},{height:to+'px',overflow:'clip'}],
      {duration:350,easing:'cubic-bezier(.22,.8,.26,1)'});
  }
}

// 用卡片和弹窗的中心偏移、宽高比还原卡片位置。关闭时重新测量，以适应页面滚动。
function panelFrame(){
  const p=modalPanel.getBoundingClientRect(),b=modalBox.getBoundingClientRect();
  if(!p.width||!p.height||p.bottom<=0||p.top>=innerHeight||p.right<=0||p.left>=innerWidth){
    return {transform:'scale(.96)',opacity:0};
  }
  const x=p.left-b.left+(p.width-b.width)/2,y=p.top-b.top+(p.height-b.height)/2;
  return {transform:'translate('+x+'px,'+y+'px) scale('+p.width/b.width+','+p.height/b.height+')',opacity:0};
}

function openModal(kind,title,build){
  modalVersion++;
  modalMotion?.cancel();
  modalResize?.cancel();
  modalBox.style.height='';
  modalPanel=document.querySelector('.more[data-zoom="'+kind+'"]').closest('.panel');
  $('modal-title').textContent=title;
  const body=$('modal-body');body.innerHTML='';
  modal.classList.remove('closing');
  modal.classList.add('show');
  modalBox.inert=false;
  build(body);
  if(!reducedMotion.matches){
    modalMotion=modalBox.animate([panelFrame(),{transform:'none',opacity:1}],
      {duration:400,easing:'cubic-bezier(.2,.8,.25,1)'});
  }
}
async function closeModal(){
  if(!modal.classList.replace('show','closing'))return;
  const version=modalVersion;
  modalBox.inert=true;
  // 从当前动画帧收回，冻结高度并终止加载，避免关闭途中内容变化。
  const style=getComputedStyle(modalBox);
  const current={transform:style.transform,opacity:style.opacity};
  const height=modalBox.offsetHeight;
  stopExplorer();
  if(weekAbort){weekAbort.abort();weekAbort=null;}
  modalMotion?.cancel();
  modalResize?.cancel();
  modalBox.style.height=height+'px';
  if(!reducedMotion.matches){
    modalMotion=modalBox.animate([current,panelFrame()],
      {duration:300,easing:'cubic-bezier(.4,0,.3,1)',fill:'forwards'});
    await modalMotion.finished.catch(()=>{});
  }
  if(version!==modalVersion)return;
  modal.classList.remove('closing');
  modalMotion?.cancel();
  modalBox.style.height='';
  $('modal-body').replaceChildren();
}
$('modal-close').addEventListener('click',closeModal);
$('modal').addEventListener('click',e=>{if(e.target.id==='modal')closeModal();});
document.addEventListener('keydown',e=>{if(e.key==='Escape')closeModal();});
async function zoom(kind,range){
  if(['curve','week','daily'].includes(kind)){
    openExplorer(kind,range);
  }else if(kind==='cycles'){
    openCycles();
  }
}
document.querySelectorAll('.more[data-zoom]').forEach(el=>{
  el.addEventListener('click',e=>{e.preventDefault();e.stopPropagation();zoom(el.dataset.zoom);});
});
document.querySelectorAll('.panel[data-zoom]').forEach(el=>{
  el.addEventListener('dblclick',e=>{
    if(e.target.closest('.more,tr[data-day]'))return;
    e.preventDefault();zoom(el.dataset.zoom);
  });
});
const _q=new URLSearchParams(location.search);
const _zoomRaw=_q.get('zoom');
const _zoom=_zoomRaw==='usage'?'week':_zoomRaw;   // 兼容旧链接
const _zoomR=_q.get('range');
if(_zoom)setTimeout(()=>zoom(_zoom,_zoomR),400);
loadConfig().catch(e=>{ $('protocol-msg').textContent=$('hid-msg').textContent='读取配置失败，请刷新重试'; toast('读取配置失败：'+e,true); });
document.addEventListener('visibilitychange',()=>{
  forcePanels=true;
  refreshDashboard();
});
refreshDashboard();
setInterval(refreshDashboard,5000);

// 说明统一移到页面顶层，避开卡片和折叠面板的裁剪。
function installHelp(){
  let active=null, pinned=false, timer;
  function hide(){
    clearTimeout(timer);
    if(active)active.tip.hidden=true;
    active=null;
    pinned=false;
  }
  function leave(){
    if(!pinned)timer=setTimeout(hide,160);
  }
  function show(button,tip){
    hide();
    active={button,tip};
    const r=button.getBoundingClientRect();
    tip.hidden=false;
    const estimate=tip.id==='estimate-tip';
    if(estimate)tip.style.maxHeight=Math.max(0,Math.max(r.top,innerHeight-r.bottom)-20)+'px';
    const anchor=estimate?r.left:r.left+(r.width-tip.offsetWidth)/2;
    const left=Math.min(innerWidth-tip.offsetWidth-12,anchor);
    tip.style.left=Math.max(12,left)+'px';
    const above=r.top-tip.offsetHeight-8;
    const below=r.bottom+8;
    const top=above>=8||r.top>innerHeight-r.bottom?above:below;
    tip.style.top=Math.max(8,Math.min(top,innerHeight-tip.offsetHeight-8))+'px';
  }
  document.querySelectorAll('.help,.estimate-help').forEach(button=>{
    const tip=$(button.getAttribute('aria-describedby'));
    document.body.append(tip);
    button.onpointerenter=e=>{
      if(e.pointerType==='touch')return;
      if(active?.button===button)clearTimeout(timer);
      else show(button,tip);
    };
    button.onpointerleave=leave;
    tip.onpointerenter=()=>clearTimeout(timer);
    tip.onpointerleave=leave;
    button.onfocus=()=>{if(button.matches(':focus-visible'))show(button,tip)};
    button.onblur=()=>{if(active?.button===button&&!tip.matches(':hover'))hide()};
    button.onclick=()=>{
      if(active?.button===button&&pinned){hide();return;}
      show(button,tip);
      pinned=true;
    };
  });
  document.addEventListener('pointerdown',e=>{
    if(active&&!active.button.contains(e.target)&&!active.tip.contains(e.target))hide();
  });
  document.addEventListener('keydown',e=>{if(e.key==='Escape')hide()});
  window.addEventListener('scroll',e=>{if(e.target!==active?.tip)hide()},true);
  window.addEventListener('resize',hide);
}
installHelp();
