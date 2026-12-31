function fieldLabel(el){
  const lab=el.labels?.[0],node=lab&&lab.firstChild;
  const t=node&&node.nodeValue?node.nodeValue.trim():'';
  return t||el.dataset.key;
}
const numKeys=new Set(['port','sleep_s','tick_s','offline_after_fails','history_interval_s','data_max_mb','cycle_full_level','cycle_debounce_min','cycle_dead_hours','read_timeout_ms','read_deadline_ms','retries']);
const fields=[...document.querySelectorAll('[data-key]')];
const $=id=>document.getElementById(id);
function toast(text,err){const t=$('toast');t.textContent=text;t.className='show'+(err?' err':'');clearTimeout(t._t);t._t=setTimeout(()=>t.className='',4000);}
function fmtSince(iso){if(!iso)return '--';const d=new Date(iso);return '自 '+d.toLocaleTimeString('zh-CN',{hour:'2-digit',minute:'2-digit'});}
async function loadConfig(){
  const c=await (await fetch('/api/config',{cache:'no-store'})).json();
  for(const el of fields){
    const k=el.dataset.key;
    if(el.type==='checkbox') el.checked=!!c[k];
    else if(k==='pids') el.value=(c[k]||[]).join(',');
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
function renderEstimate(){
  const info=insights, b=batteryStatus;
  const left=$('remaining'), detail=$('estimate-detail'), rate=$('drain-rate');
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
  rate.textContent='折算满电 '+info.full_h.toFixed(1)+' 小时 · 每小时耗电 '+(100/info.full_h).toFixed(2)+'%';
  if(!b || b.stale || b.link?.state!=='online' || b.battery?.level==null){
    left.textContent='等待最新无线读数';
  }else if(b.battery.wired){
    left.textContent='拔线后估算';
  }else{
    const hours=info.full_h*b.battery.level/100;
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
    const r=await fetch('/battery',{cache:'no-store'});
    const b=await r.json();
    batteryStatus=b;
    renderEstimate();
    const lv=b.battery&&b.battery.level;
    $('level').textContent=lv==null?'--':lv;
    $('bar').style.width=(lv||0)+'%';
    $('bar').style.background=lv==null?'var(--line)':(lv<30?'var(--bad)':lv<60?'var(--orange)':'var(--accent)');
    const st=b.battery&&b.battery.status;
    $('bstate').textContent=st==='wired'?'有线（读数虚高）':st==='discharging'?'无线放电':'未知';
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
$('f').addEventListener('submit',async e=>{
  e.preventDefault();
  const body={};
  for(const el of fields){
    const k=el.dataset.key;
    if(el.type==='checkbox') body[k]=el.checked;
    else if(k==='pids') body[k]=el.value.split(',').map(s=>s.trim()).filter(Boolean);
    else if(numKeys.has(k)){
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
  $('save').disabled=true; $('msg').textContent='保存中…'; $('msg').className='msg';
  // 记下当前实例的启动时刻：重启后 /health 必须报另一个值。
  // 只靠 uptime_s<20 会把"老进程本来就很年轻"误判成重启成功。
  let prevStart=null;
  try{
    const h0=await fetch('/health',{cache:'no-store'});
    if(h0.ok)prevStart=(await h0.json()).started_unix;
  }catch(_){}
  // fetch 默认没有超时：连接被内核接住但没人处理时会永远等下去，
  // 页面就卡在"保存中"。12 秒足够走完保存 + 一次重启。
  const ctl=new AbortController();
  const guard=setTimeout(()=>ctl.abort(),12000);
  try{
    const r=await fetch('/api/config',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body),signal:ctl.signal});
    const j=await r.json();
    if(!j.ok){ $('msg').textContent=j.error||'保存失败'; $('msg').className='msg err'; $('save').disabled=false; return; }
    if(!j.restarting){
      // 只改了开机自启：写注册表即生效，不重启
      toast(j.changed?'已保存':'没有需要保存的改动');
      $('msg').textContent='已生效';
      $('msg').className='msg';
      $('save').disabled=false;
      return;
    }
    if(j.next_url){
      // 端口/监听地址变了：旧地址马上没人听，跨源轮询也过不去，
      // 只能明确告诉用户去哪个新地址（审查 P2-08）
      toast('已保存，监听地址已变更');
      $('msg').innerHTML='服务已在 <a href="'+j.next_url+'" target="_blank" rel="noreferrer">'+j.next_url+'</a> 重启，请打开新地址';
      $('save').disabled=false;
      return;
    }
    toast('已保存，正在重启…');
    $('msg').textContent='服务重启中…';
    for(let i=0;i<25;i++){
      await new Promise(r=>setTimeout(r,600));
      try{
        const h=await fetch('/health',{cache:'no-store'});
        if(!h.ok) continue;              // 退场中的老进程会回 503
        const jh=await h.json();
        // 实例代次变了才算重启完成；拿不到 started_unix 时退回 uptime 判断
        const fresh=(typeof prevStart==='number'&&typeof jh.started_unix==='number')
          ? jh.started_unix!==prevStart
          : (typeof jh.uptime_s==='number'&&jh.uptime_s<20);
        if(jh.ok&&fresh){
          toast('已重启，设置生效'); $('msg').textContent='已生效'; $('save').disabled=false; loadStatus(); return;
        }
      }catch(_){}
    }
    toast('服务未在预期时间内恢复，请检查 data/hidread.log',true);
    $('msg').textContent='重启超时，请刷新页面确认';
    $('save').disabled=false;
  }catch(err){
    const timeout=err&&err.name==='AbortError';
    $('msg').textContent=timeout?'请求超时：设置可能已保存，请刷新页面确认':'请求失败：'+err;
    $('msg').className='msg err';
    $('save').disabled=false;
  }finally{ clearTimeout(guard); }
});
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
  const padL=42,padR=14,padT=14,padB=26;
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
    ctx.strokeStyle=appearance.colors.faint;ctx.beginPath();ctx.moveTo(x(t),padT);ctx.lineTo(x(t),H-padB);ctx.stroke();
    ctx.fillStyle=appearance.colors.sub;
    const date=dayKey(dd);
    const lbl=dateLabel?(span>24*365?date.slice(0,7):date.slice(5)):hhmm(t);
    ctx.fillText(lbl,x(t),H-6);
  }

  // 每天 0 点的分隔线：让跨天的曲线一眼能切开
  if(span>24 && span<=24*31){
    ctx.save();
    ctx.strokeStyle=appearance.colors.line;
    ctx.lineWidth=1;
    ctx.setLineDash([4,4]);
    const d=new Date(t0*1000);
    d.setHours(0,0,0,0);
    if(d.getTime()/1000<t0)d.setDate(d.getDate()+1);
    for(;d.getTime()/1000<=t1;d.setDate(d.getDate()+1)){
      const px=x(d.getTime()/1000);
      ctx.beginPath();
      ctx.moveTo(px,padT);
      ctx.lineTo(px,H-padB);
      ctx.stroke();
    }
    ctx.restore();
  }
}

function drawCurve(cv,points,axes,windowData,layer){
  const preview=cv?.id==='curve-thumb';
  const {ctx,w:W,hh:H}=layer||fitCanvas(cv,axes&&!preview?380:0);
  ctx.clearRect(0,0,W,H);
  const padL=axes?42:4,padB=axes?26:4,padT=axes?14:6,padR=axes?14:8;
  const pts=points.filter(p=>p.level!==null);
  if(!pts.length&&layer)return;
  if(!pts.length){ctx.fillStyle=appearance.colors.sub;ctx.font='12px system-ui';ctx.textAlign='left';ctx.fillText('暂无数据',padL+4,H/2);return;}
  const t0=windowData?.from_s ?? points[0].t;
  const t1=windowData?.until_s ?? (points[points.length-1].t||t0+1);
  const x=t=>padL+(t-t0)/((t1-t0)||1)*(W-padL-padR);
  const y=v=>H-padB-(v/100)*(H-padT-padB);

  if(axes&&!layer)drawCurveGrid(ctx,W,H,t0,t1);

  // 离线底带：先把碎片合并，再过滤过窄的段——
  // 鼠标休眠时采样点是"离线-在线-离线"交替的，逐点画会变成满屏竖条
  if(axes){
    const bands=[];
    let start=null;
    for(const p of points){
      const off=(p.level===null||p.link==='offline');
      if(off&&start===null)start=p.t;
      if(!off&&start!==null){bands.push([start,p.t]);start=null;}
    }
    if(start!==null)bands.push([start,t1]);

    // 相邻离线段的间隔不到 2.5 个采样间隔就并成一段
    const gapTol=Math.max(1,(t1-t0)/Math.max(1,points.length))*2.5;
    const merged=[];
    for(const b of bands){
      const last=merged[merged.length-1];
      if(last&&(b[0]-last[1])<=gapTol)last[1]=b[1];
      else merged.push([b[0],b[1]]);
    }

    ctx.fillStyle='rgba(148,163,184,.13)';
    for(const band of merged){
      const xa=x(band[0]),xb=x(band[1]);
      if(xb-xa<8)continue;   // 太窄的碎片不画，纯噪音
      ctx.fillRect(xa,padT,xb-xa,H-padT-padB);
    }
  }

  // 渐变面积（缩略图铺淡色，放大图更明显）
  const gapLimit=Math.min(3600*6,Math.max(60,(t1-t0)/Math.max(1,points.length))*3);
  if(pts.length>1){
    const g=ctx.createLinearGradient(0,padT,0,H-padB);
    g.addColorStop(0,'rgba('+appearance.colors.rgb+','+(axes?.16:.08)+')');
    g.addColorStop(1,'rgba('+appearance.colors.rgb+',.02)');
    let run=[];
    const flush=()=>{
      if(run.length>1){
        ctx.beginPath();ctx.moveTo(x(run[0].t),H-padB);
        run.forEach(p=>ctx.lineTo(x(p.t),y(p.level)));
        ctx.lineTo(x(run[run.length-1].t),H-padB);ctx.closePath();
        ctx.fillStyle=g;ctx.fill();
      }
      run=[];
    };
    for(const p of points){
      if(p.level===null){flush();continue;}
      if(run.length && p.t-run[run.length-1].t>gapLimit)flush();
      run.push(p);
    }
    flush();
  }

  let prev=null;
  // 点太密时不再逐个画圆点，否则 24h/461 点会糊成一条色带
  const dense=points.length>140;
  // 间隔超过约 3 个采样周期就断开：离线期间零星读到的点不该连成直线
  for(const p of points){
    if(p.level===null){prev=null;continue;}
    const px=x(p.t),py=y(p.level);
    const adjacent=prev&&(p.t-prev.t)<=gapLimit;
    if(adjacent){
      ctx.beginPath();ctx.moveTo(x(prev.t),y(prev.level));ctx.lineTo(px,py);
      ctx.setLineDash(p.wired?[4,3]:[]);
      ctx.strokeStyle=p.wired?appearance.colors.orange:appearance.colors.accent;ctx.lineWidth=axes?2:1.6;ctx.stroke();
    }else if(axes){
      // 孤立点：画淡一点的小圆点，表明"这段只有零星读数"
      ctx.globalAlpha=.55;
      ctx.beginPath();ctx.arc(px,py,1.6,0,Math.PI*2);
      ctx.fillStyle=p.wired?appearance.colors.orange:appearance.colors.accent;ctx.fill();
      ctx.globalAlpha=1;
    }
    // 点数很少时补圆点：进程刚启动只有 1 个采样点，否则整张图是空的
    if(!dense){
      ctx.beginPath();ctx.arc(px,py,axes?2:1.6,0,Math.PI*2);
      ctx.fillStyle=p.wired?appearance.colors.orange:appearance.colors.accent;ctx.fill();
    }
    prev=p;
  }
  ctx.setLineDash([]);
  if(layer)return;
  cv._curve={points,axes,x,y,W,H};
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
      if(p.level===null)continue;
      const dd=Math.abs(d.x(p.t)-mx);
      if(dd<bd){bd=dd;best=p;}
    }
    octx.clearRect(0,0,w,h);
    if(!best||bd>60){tip.style.display='none';return;}
    const px=d.x(best.t),py=d.y(best.level);
    octx.setLineDash([3,3]);octx.strokeStyle=appearance.colors.sub;octx.lineWidth=1;
    octx.beginPath();octx.moveTo(px,10);octx.lineTo(px,h-24);octx.stroke();octx.setLineDash([]);
    octx.beginPath();octx.arc(px,py,4,0,Math.PI*2);octx.fillStyle=appearance.colors.text;octx.fill();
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
    +'<td class="n">'+(c.online_recorded?c.online_text:'—')+'</td>'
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
    const [h,d,w,cy]=await Promise.all([
      fetch('/history?hours=168&max=2500',{cache:'no-store'}).then(r=>r.json()),
      fetch('/daily?days=7',{cache:'no-store'}).then(r=>r.json()),
      fetch('/week',{cache:'no-store'}).then(r=>r.json()),
      // 单独兜底：周期接口挂了不该让曲线和时段一起白屏
      fetch('/cycles?limit=10',{cache:'no-store'}).then(r=>r.json()).catch(()=>null)
    ]);
    renderInsights(cy?.insights ?? null);
    $('backup-status').textContent=cy?.backup_status || '暂时无法读取备份状态';
    const dailyCache=d.days.slice().reverse();
    const thumb=$('curve-thumb');
    const bounds={from_s:Date.parse(h.from)/1000,until_s:Date.parse(h.to)/1000};
    $('curve-sum').textContent=h.stats.min==null?'暂无电量记录':
      '最低 '+h.stats.min+'% · 最高 '+h.stats.max+'% · 蓝色为无线，橙色为有线';
    const draw=()=>drawCurve(thumb,h.points,true,bounds);
    draw();
    fitOn(thumb,draw);
    renderDaily($('daily-body'),dailyCache,false,date=>openExplorer('daily','7',date));
    lastWeek=w;
    drawWeek($('week-thumb'),w,280);
    fitOn($('week-thumb'),()=>{if(lastWeek)drawWeek($('week-thumb'),lastWeek,280);});
    $('week-sum').textContent='本周合计 '+fmtDur(w.total_s)+' · 每天平均 '+fmtDur(Math.round(w.total_s/7))
      +' · 时间轴 '+hourLabel(w.range.from)+'–'+hourLabel(w.range.to)+'（按本周记录）';
    if(cy){
      const cycleRows=cy.history||[];
      renderCycles($('cycle-body'),cycleRows.slice(0,10),false,openCycles);
      $('cycle-sum').textContent=cycleSummary(cy.stats);
    }else{
      $('cycle-sum').textContent='周期记录读取失败';
    }
  }catch(e){}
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
loadPanels();
setInterval(loadPanels,60000);
loadConfig().catch(e=>toast('读取配置失败：'+e,true));
loadStatus();
setInterval(loadStatus,5000);

// 设置说明统一移到页面顶层，避开折叠面板的裁剪。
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
    const left=Math.min(innerWidth-tip.offsetWidth-12,r.left+r.width/2-tip.offsetWidth/2);
    tip.style.left=Math.max(12,left)+'px';
    const above=r.top-tip.offsetHeight-8;
    tip.style.top=(above>=8?above:r.bottom+8)+'px';
  }
  document.querySelectorAll('.help').forEach(button=>{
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
    button.onblur=()=>{if(active?.button===button)hide()};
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
  window.addEventListener('scroll',hide,true);
  window.addEventListener('resize',hide);
}
installHelp();
