// 业务日从本地 04:00 开始。日期运算只处理日历，不用固定秒数跨越夏令时。
function dayKey(d){
  return [d.getFullYear(),String(d.getMonth()+1).padStart(2,'0'),String(d.getDate()).padStart(2,'0')].join('-');
}
function shiftDay(key,n){
  const d=new Date(key+'T12:00:00');
  d.setDate(d.getDate()+n);
  return dayKey(d);
}
function businessKey(d){
  return shiftDay(dayKey(d),d.getHours()<4?-1:0);
}
function dayCount(a,b){
  return 1+(Date.parse(b)-Date.parse(a))/86400000;
}
function monthStart(key,n=0){
  const d=new Date(key.slice(0,7)+'-01T12:00:00');
  d.setMonth(d.getMonth()+n);
  return dayKey(d);
}
function monday(key){
  return shiftDay(key,-((new Date(key+'T12:00:00').getDay()+6)%7));
}

let explorerCleanup;
function stopExplorer(){
  explorerCleanup?.();
  explorerCleanup=null;
}
function openExplorer(kind,range,selectedDate){
  stopExplorer();
  const today=businessKey(new Date());
  const curve=kind==='curve',daily=kind==='daily';
  const title=daily?'每日使用':curve?'电量曲线':'使用时段';
  const presets=daily
    ? [['7','近 7 天'],['14','近 14 天'],['30','近 30 天'],['month','按月'],['year','按年']]
    : curve
    ? [['1','1 天'],['3','3 天'],['7','7 天'],['30','30 天'],['90','90 天'],['180','半年'],['365','一年'],['all','全部']]
    : [['week','本周'],['30','近 30 天'],['month','按月'],['year','按年']];
  const initial=presets.some(([v])=>v===range)?range:(daily?'14':curve?'7':'30');
  let state, previous, controller, cleanup, full=false;
  function clear(){
    controller?.abort();
    cleanup?.();
    cleanup=null;
    if(weekAbort)weekAbort.abort();
  }
  const box=$('modal-body').parentElement;
  explorerCleanup=()=>{
    clear();
    modalResize?.cancel();
    box.style.height='';
  };

  function period(mode,anchor){
    let start,end;
    if(mode==='year'){
      start=anchor.slice(0,4)+'-01-01';
      end=anchor.slice(0,4)+'-12-31';
    }else if(mode==='month'){
      start=monthStart(anchor);
      end=shiftDay(monthStart(anchor,1),-1);
    }else if(mode==='week'){
      start=monday(anchor);
      end=shiftDay(start,6);
    }else{
      end=anchor;
      start=mode==='all'?'all':shiftDay(end,1-Number(mode));
    }
    return {mode,start,end};
  }
  function move(n){
    const {mode,start,end}=state;
    if(state.detail){detail(shiftDay(start,n));return;}
    if(mode==='month'||mode==='year'){
      show(period(mode,monthStart(start,n*(mode==='year'?12:1))));
    }else if(mode==='week'){
      show(period(mode,shiftDay(start,n*7)));
    }else{
      const days=dayCount(start,end);
      const to=shiftDay(end,n*days);
      const last=to>today?today:to;
      show({mode,start:shiftDay(last,1-days),end:last});
    }
  }
  function detail(date){
    if(date>today)return;
    if(!state.detail){
      previous=state;
      if(daily)previous.scroll=$('daily-scroll')?.scrollTop||0;
    }
    show({mode:'1',start:date,end:date,detail:true});
  }
  function latest(){
    if(state.detail){detail(today);return;}
    if(state.mode==='custom'){
      const days=dayCount(state.start,state.end);
      show({mode:'custom',start:shiftDay(today,1-days),end:today});
    }else show(period(state.mode,today));
  }
  openModal(kind,title,body=>{
    body.innerHTML='<div class="range-tabs" id="period-tabs"></div>'
      +'<div class="period-nav"><button id="back-view">← 返回</button><button id="earlier">‹ 上一段</button>'
      +'<div id="date-fields"></div><button id="later">下一段 ›</button>'
      +'<button id="latest">回到最近</button><label id="axis-option"><input type="checkbox" id="full-axis">完整 24 小时</label></div>'
      +'<div id="period-info" class="stats-line" role="status"></div><div id="period-plot"></div>';
    if(daily)$('period-tabs').classList.add('daily-tabs');
    for(const [v,label] of presets){
      const tab=document.createElement('button');
      tab.dataset.mode=v;
      tab.textContent=label;
      tab.onclick=()=>show(period(v,today));
      $('period-tabs').append(tab);
    }
    $('earlier').onclick=()=>move(-1);
    $('later').onclick=()=>move(1);
    $('latest').onclick=latest;
    $('back-view').onclick=()=>show(previous);
    $('full-axis').onchange=e=>{full=e.target.checked;show(state);};
    if(selectedDate){
      previous=period(initial,today);
      show({mode:'1',start:selectedDate,end:selectedDate,detail:true});
    }else show(period(initial,today));
  });

  function controls(){
    const {mode,start,end}=state;
    const single=mode==='1';
    $('modal-body').parentElement.scrollTop=0;
    $('modal-title').textContent=single?'单日详情 · 电量与使用时段':title;
    $('period-tabs').hidden=!!state.detail;
    $('back-view').hidden=!state.detail;
    $('axis-option').hidden=curve||daily||single||mode==='year';
    $('period-info').classList.toggle('week-info',!$('axis-option').hidden);
    $('period-info').classList.toggle('daily-info',daily&&!single);
    $('earlier').disabled=start==='all'||start<'1001-01-01';
    $('later').disabled=end>=today;
    $('earlier').textContent='‹ 上一'+(single?'天':mode==='year'?'年':mode==='month'?'月':mode==='week'?'周':'段');
    $('later').textContent='下一'+(single?'天':mode==='year'?'年':mode==='month'?'月':mode==='week'?'周':'段')+' ›';
    for(const tab of $('period-tabs').children){
      tab.classList.toggle('on',tab.dataset.mode===mode);
    }
    const fields=$('date-fields');
    fields.replaceChildren();
    function field(type,value,label,max){
      const el=document.createElement('input');
      el.type=type;el.value=value;el.max=max;
      el.min=type==='number'?'1000':type==='month'?'1000-01':'1000-01-01';
      el.setAttribute('aria-label',label);
      el.required=true;fields.append(el);
      return el;
    }
    if(mode==='year'||mode==='month'){
      const year=mode==='year';
      const size=year?4:7;
      const pick=field(year?'number':'month',start.slice(0,size),year?'年份':'月份',today.slice(0,size));
      pick.onchange=()=>{if(pick.reportValidity())show(period(mode,pick.value+(year?'-01-01':'-01')));};
    }else if((!curve&&!daily)||single){
      const pick=field('date',end>today?today:end,'跳转日期',today);
      pick.onchange=()=>{
        if(!pick.reportValidity())return;
        if(state.detail)detail(pick.value);
        else show(period(mode,pick.value));
      };
    }else{
      const a=field('date',start==='all'?'':start,'起始日期',today);
      fields.append('至');
      const b=field('date',end,'结束日期',today);
      const go=document.createElement('button');
      go.textContent='查看';
      go.onclick=()=>{
        if(!a.reportValidity()||!b.reportValidity())return;
        if(a.value>b.value){toast('起始日期不能晚于结束日期',true);return;}
        if(daily && dayCount(a.value,b.value)>366){toast('一次最多查看 366 天，可翻页查看更早记录',true);return;}
        show({mode:!daily&&a.value===b.value?'1':'custom',start:a.value,end:b.value});
      };
      fields.append(go);
    }
  }

  async function show(next){
    const plot=$('period-plot'),info=$('period-info');
    // 加载期间保留上次画面，锁定弹窗高度，避免居中的窗口先缩再放。
    if(plot.hasChildNodes()){
      box.style.height=box.offsetHeight+'px';
      info.style.minHeight=getComputedStyle(info).height;
      modalResize?.cancel();
    }
    clear();
    state=next;
    controls();
    const {mode,start,end}=next;
    const single=mode==='1';
    controller=new AbortController();
    const {signal}=controller;
    plot.inert=true;
    plot.setAttribute('aria-busy','true');
    if(!plot.hasChildNodes()){
      const height=single||curve?'410px':daily?'min(44vh,420px)':'clamp(340px,88vh - 244px,740px)';
      plot.style.minHeight=height;
      info.textContent='正在读取记录…';
      box.style.height=box.offsetHeight+'px';
    }
    const loading=setTimeout(()=>{
      if(!signal.aborted)info.textContent='正在读取记录…';
    },220);
    async function get(url){
      const r=await fetch(url,{cache:'no-store',signal});
      if(!r.ok)throw Error('读取失败，请检查日期或服务状态');
      return r.json();
    }
    try{
      if(daily&&!single){
        const query='?start='+start+'&days='+dayCount(start,end);
        const {days}=await get('/daily'+query);
        if(signal.aborted)return;
        const total=days.reduce((sum,d)=>sum+d.online_s,0);
        const active=days.filter(d=>d.online_s>0).length;
        info.textContent=start+' 至 '+(days.at(-1)?.date||end)+' · 合计 '+fmtDur(total)
          +' · 日均 '+fmtDur(total/Math.max(days.length,1))+' · 使用 '+active+' 天';
        const link=document.createElement('a');
        link.href='/daily.csv'+query;
        link.textContent='导出当前范围 CSV';
        info.append(link);
        plot.innerHTML='<div id="daily-scroll"><table class="daily-table"><thead><tr>'
          +'<th>日期</th><th>唤醒</th><th>在线</th><th>首次</th><th>末次</th><th>最长会话</th>'
          +'<th>电量范围</th><th>有线</th></tr></thead><tbody id="m-daily"></tbody></table></div>';
        renderDaily($('m-daily'),days.slice().reverse(),true,detail);
        $('daily-scroll').scrollTop=next.scroll||0;
        return;
      }
      const [h,w]=await Promise.all([
        (curve||single)?get('/history?start='+start+'&end='+end+'&max=3500'):null,
        (!curve||single)?get('/week?start='+start+'&days='+dayCount(start,end)):null
      ]);
      if(signal.aborted)return;
      const oldCurve=plot.querySelector('#curve-big');
      const oldWeek=plot.querySelector('#week-big');
      const view=oldWeek?.weekView;
      const previousWeek=view&&{...view,offset:view.offset-oldWeek.parentElement.scrollLeft};
      const wasCalendar=!!plot.querySelector('#year-grid');
      plot.replaceChildren();
      if(h){
        if(start==='all')$('date-fields').querySelector('input').value=h.start;
        info.textContent=(single?h.start+' 04:00 至次日 04:00':h.start+' 至 '+h.end+' · 每天 04:00 起')+' · '+(h.stats.min==null?'暂无电量记录':
          '最低 '+h.stats.min+'% · 最高 '+h.stats.max+'% · '+h.samples.toLocaleString()+' 个采样点');
        if(single)drawDayStrip(plot,w.days[0]);
        cleanup=mountPeriodCurve(plot,h,single?null:detail,oldCurve?.curveView);
      }else{
        const active=w.days.filter(d=>d.total_s>0).length;
        const elapsed=w.days.filter(d=>d.date<=today).length;
        info.textContent=start+' 至 '+end+' · 合计 '+fmtDur(w.total_s)+' · 日均 '+fmtDur(w.total_s/Math.max(1,elapsed))+' · 使用 '+active+' 天';
        if(mode==='year')drawCalendar(plot,w,detail);
        else{
          cleanup=mountPeriodWeek(plot,w,full,detail,previousWeek);
          if(wasCalendar&&!reducedMotion.matches)plot.animate([{opacity:0},{opacity:1}],{duration:240});
        }
      }
    }catch(e){
      if(!signal.aborted){
        info.textContent='无法显示记录 · '+e.message;
        plot.replaceChildren();
      }
    }finally{
      clearTimeout(loading);
      if(!signal.aborted){
        const from=box.offsetHeight;
        box.style.height='';
        plot.style.minHeight='';
        info.style.minHeight='';
        plot.inert=false;
        plot.removeAttribute('aria-busy');
        animateModalHeight(from);
      }
    }
  }
}

function drawCalendar(host,week,detail){
  host.innerHTML='<div class="calendar-scroll"><div id="year-grid"></div></div>'
    +'<div class="calendar-caption"><span id="day-summary">点击日期查看当天电量和使用时段</span>'
    +'<span id="scale">0 小时 </span></div>';
  const grid=$('year-grid');
  const colors=['faint','heat1','heat2','heat3','accent'].map(name=>'var(--'+name+')');
  const offset=dayCount(monday(week.start),week.start)-1;
  const columns=Math.ceil((week.days.length+offset)/7);
  grid.style.gridTemplateColumns='28px repeat('+columns+',minmax(11px,1fr))';
  function add(el,col,row){
    el.style.gridColumn=col;
    el.style.gridRow=row;
    grid.append(el);
  }
  for(let i=0;i<7;i++){
    const label=document.createElement('span');
    label.textContent='周'+WK[i];
    add(label,1,i+2);
  }
  week.days.forEach((d,i)=>{
    const col=2+Math.floor((offset+i)/7);
    if(d.date.endsWith('-01')){
      const label=document.createElement('span');
      label.textContent=Number(d.date.slice(5,7))+'月';
      add(label,col+' / span 3',1);
    }
    const cell=document.createElement('button');
    const hours=d.total_s/3600;
    const index=hours===0?0:hours<2?1:hours<5?2:hours<8?3:4;
    cell.dataset.date=d.date;
    cell.style.setProperty('--delay',(col-2)*6+'ms');
    cell.disabled=d.date>week.today;
    cell.style.backgroundColor=cell.disabled?'transparent':colors[index];
    if(d.date===week.today)cell.className='today';
    cell.title=d.date+' · '+(cell.disabled?'尚未到来':hours?'在线 '+fmtDur(d.total_s):'无在线记录');
    cell.setAttribute('aria-label',cell.title);
    cell.onfocus=cell.onmouseenter=()=>{$('day-summary').textContent=cell.title;};
    cell.onclick=()=>detail(d.date);
    add(cell,col,2+(offset+i)%7);
  });
  colors.forEach((c,i)=>{
    const swatch=document.createElement('i');
    swatch.style.backgroundColor=c;
    swatch.title=['无记录','不足 2 小时','2 至 5 小时','5 至 8 小时','8 小时及以上'][i];
    $('scale').append(swatch);
  });
  $('scale').append(' 8 小时以上');
  const today=grid.querySelector('.today');
  if(today)grid.parentElement.scrollLeft=today.getBoundingClientRect().left-grid.getBoundingClientRect().left-grid.parentElement.clientWidth/2;
}

function animateTimeline(render,finish){
  const start=performance.now();
  let frame;
  function tick(now){
    const u=Math.min(1,Math.max(0,(now-start)/400));
    if(u===1||reducedMotion.matches){finish();return;}
    render(u*u*(3-2*u));
    frame=requestAnimationFrame(tick);
  }
  tick(start);
  return ()=>cancelAnimationFrame(frame);
}

function mountPeriodWeek(host,w,full,detail,previous){
  if(full)w.range={from:0,to:24};
  host.innerHTML='<div class="week-body" id="week-body"><canvas id="week-axis"></canvas>'
    +'<div class="week-scroll" id="week-scroll"><canvas id="week-big"></canvas></div></div>'
    +'<div class="legend-heat">点击任意一列查看当天详情 · 拖动可左右浏览 · 红线为当前时间</div>';
  const box=$('week-body'),cv=$('week-big');
  let x;
  cv.onpointerdown=e=>{x=e.clientX;};
  cv.onclick=e=>{
    if(Math.abs(e.clientX-x)>4)return;
    const day=w.days[Math.floor((e.clientX-cv.getBoundingClientRect().left)/cv.columnWidth)];
    if(day && day.date<=w.today)detail(day.date);
  };
  const sc=$('week-scroll');
  const cancel=drawWeekWide(box,w,previous);
  if(!previous)sc.scrollLeft=sc.scrollWidth;
  cv.redrawTheme=()=>{
    cancel?.();
    sc.inert=false;
    drawWeekWide(box,w);
  };
  let width=box.clientWidth;
  const ro=new ResizeObserver(()=>{
    if(width===box.clientWidth)return;
    width=box.clientWidth;
    cv.redrawTheme();
  });
  ro.observe(box);
  return ()=>{cancel?.();ro.disconnect();delete cv.redrawTheme;};
}

function drawDayStrip(host,d){
  const block=document.createElement('div');
  block.className='day-strip';
  block.innerHTML='<div>在线 '+fmtDur(d.total_s)+' · '+(d.segments.length?'悬停查看时段':'无在线记录')+'</div>'
    +'<div class="strip-track"></div><div class="strip-labels"><span>04:00</span><span>10:00</span>'
    +'<span>16:00</span><span>22:00</span><span>次日 04:00</span></div>';
  for(const [a,b] of d.segments){
    const bar=document.createElement('i');
    bar.style.left=segOff(d,a)/24*100+'%';
    bar.style.width=(b-a)/d.span_s*100+'%';
    bar.title=hhmm(a)+' – '+hhmm(b);
    block.querySelector('.strip-track').append(bar);
  }
  host.append(block);
}

// 只缓存数据层。刻度和文字按当前时间范围重画，不随曲线一起拉伸。
function curveLayer(h,w,hh){
  if(h.image)return h;
  const image=document.createElement('canvas'),dpr=window.devicePixelRatio||1;
  image.width=Math.round(w*dpr);
  image.height=Math.round(hh*dpr);
  const ctx=image.getContext('2d');
  ctx.scale(dpr,dpr);
  const layer={ctx,w,hh};
  if(h.daily&&h.days.length)drawDailyCurve(null,h,layer);
  else drawCurve(null,h.points,true,h,layer);
  return {image,from_s:h.from_s,until_s:h.until_s};
}

function animateCurve(cv,previous,h,finish){
  const {ctx,w,hh}=fitCanvas(cv,380);
  const a=curveLayer(previous,w,hh),b=curveLayer(h,w,hh);
  const left=42,width=w-left-14;
  const image=document.createElement('canvas');
  image.width=cv.width;image.height=cv.height;
  const data=image.getContext('2d');
  data.scale(image.width/w,image.height/hh);
  const oldSpan=a.until_s-a.from_s,newSpan=b.until_s-b.from_s;
  return animateTimeline(p=>{
    // 按比例缩放时间跨度。结束时间相同时右端始终固定。
    const span=oldSpan*Math.pow(newSpan/oldSpan,p);
    const end=a.until_s+(b.until_s-a.until_s)*p;
    const begin=end-span;
    const x=t=>left+(t-begin)/span*width;
    data.clearRect(0,0,w,hh);
    function paint(source,other,alpha){
      const lo=Math.max(begin,source.from_s),hi=Math.min(end,source.until_s);
      if(hi<=lo)return;
      // 仅在两份数据重叠处过渡采样密度，新增的日期直接显示。
      function segment(t0,t1,opacity){
        if(t1<=t0||opacity<=0)return;
        const img=source.image;
        const scale=img.width/w*width/(source.until_s-source.from_s);
        const sx=left*img.width/w+(t0-source.from_s)*scale;
        data.globalAlpha=opacity;
        data.drawImage(img,sx,0,(t1-t0)*scale,img.height,x(t0),0,x(t1)-x(t0),hh);
      }
      segment(lo,Math.min(hi,other.from_s),1);
      segment(Math.max(lo,other.from_s),Math.min(hi,other.until_s),alpha);
      segment(Math.max(lo,other.until_s),hi,1);
    }
    paint(a,b,1-p);
    paint(b,a,p);
    ctx.clearRect(0,0,w,hh);
    drawCurveGrid(ctx,w,hh,begin,end);
    ctx.drawImage(image,0,0,w,hh);
    cv.curveView={image,from_s:begin,until_s:end};
  },finish);
}

function mountPeriodCurve(host,h,detail,previous){
  host.insertAdjacentHTML('beforeend','<div class="period-curve"><canvas id="curve-big"></canvas></div>'
    +'<div class="legend-heat">'+(h.daily
    ?'<i class="pale"></i>每日最低至最高<i class="blue"></i>末次电量<i class="orange"></i>当天插过线'
    :'<i class="blue"></i>无线<i class="orange"></i>有线（读数可能偏高）<i class="pale"></i>离线')
    +(detail?' · 点击图表查看单日详情':'')+'</div>');
  const cv=$('curve-big');
  let cancel;
  function draw(){
    cancel?.();
    cancel=null;
    cv.curveView=h;
    if(h.daily && h.days.length)drawDailyCurve(cv,h);
    else drawCurve(cv,h.points,true,h);
  }
  if(detail)cv.onclick=e=>{
    if(!cv.timeAt)return;
    const t=cv.timeAt(e.clientX-cv.getBoundingClientRect().left);
    if(t>=h.from_s && t<h.until_s)detail(businessKey(new Date(t*1000)));
  };
  const changed=previous&&(previous.from_s!==h.from_s||previous.until_s!==h.until_s);
  if(changed&&!reducedMotion.matches&&previous.until_s>previous.from_s&&h.until_s>h.from_s){
    cancel=animateCurve(cv,previous,h,draw);
  }else draw();
  cv.redrawTheme=draw;
  let width=cv.clientWidth;
  const ro=new ResizeObserver(()=>{
    if(width===cv.clientWidth)return;
    width=cv.clientWidth;
    draw();
  });
  ro.observe(cv);
  return ()=>{cancel?.();ro.disconnect();delete cv.redrawTheme;};
}

function drawDailyCurve(cv,h,layer){
  const {ctx,w,hh}=layer||fitCanvas(cv,380);
  const left=42,right=14,top=14,bottom=hh-26;
  const span=h.until_s-h.from_s;
  const x=t=>left+(t-h.from_s)/span*(w-left-right);
  const y=v=>bottom-v/100*(bottom-top);
  if(!layer)drawCurveGrid(ctx,w,hh,h.from_s,h.until_s);
  const width=Math.max(1,Math.min(8,(w-left-right)/dayCount(h.start,h.end)*0.72));
  const lookup=new Map();
  let prev=null;
  for(const d of h.days){
    lookup.set(d.date,d);
    const px=x(Date.parse(d.date+'T16:00:00')/1000);
    ctx.fillStyle=appearance.colors.range;
    ctx.fillRect(px-width/2,y(d.max),width,Math.max(2,y(d.min)-y(d.max)));
    if(prev && dayCount(prev.date,d.date)===2){
      ctx.strokeStyle=appearance.colors.accent;ctx.lineWidth=1.5;
      ctx.beginPath();ctx.moveTo(prev.x,y(prev.last));ctx.lineTo(px,y(d.last));ctx.stroke();
    }
    ctx.fillStyle=appearance.colors.accent;ctx.fillRect(px-1.25,y(d.last)-1.25,2.5,2.5);
    if(d.wired){
      ctx.fillStyle=appearance.colors.orange;ctx.fillRect(px-width/2,bottom+4,width,4);
    }
    prev={...d,x:px};
  }
  if(layer)return;
  cv.timeAt=px=>h.from_s+(px-left)/(w-left-right)*span;
  const host=cv.parentElement;
  const tip=host.querySelector('.heat-tip')||document.createElement('div');
  tip.className='heat-tip';tip.style.display='none';host.append(tip);
  cv.onmousemove=e=>{
    const px=e.clientX-cv.getBoundingClientRect().left;
    const d=lookup.get(businessKey(new Date(cv.timeAt(px)*1000)));
    if(!d){tip.style.display='none';return;}
    tip.textContent=d.date+' · '+d.min+'–'+d.max+'% · 末次 '+d.last+'%'+(d.wired?' · 有线':'');
    placeTip(tip,host,px,y(d.max)-8);
  };
  cv.onmouseleave=()=>{tip.style.display='none';};
}
