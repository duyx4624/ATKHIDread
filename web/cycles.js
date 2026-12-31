// 打开时取一次完整账本。筛选、统计、翻页、导出共享同一份快照。
const PAGE_SIZE=20;
function cycleDay(c){
  const t=c.end_unix==null?Date.parse(c.end_at):c.end_unix*1000;
  return Number.isFinite(t)?businessKey(new Date(t)):'';
}
function cycleStats(rows){
  const discharges=rows.filter(c=>c.kind==='discharge');
  const measured=c=>c.start_level!=null && c.end_level!=null && c.end_unix>c.start_unix && c.start_unix!=null;
  const valid=discharges.filter(c=>measured(c) && ['charged','partial'].includes(c.quality)
    && c.online_recorded && c.online_s>0 && c.online_s<=c.duration_s);
  const charges=rows.filter(c=>c.kind==='charge' && measured(c) && ['full','partial','backfill'].includes(c.quality)
    && c.duration_s>0);
  const mean=(list,key)=>list.length?fmtDur(list.reduce((s,c)=>s+c[key],0)/list.length):'—';
  return [
    ['放电周期',discharges.length+' 次'],
    ['平均在线续航 · '+valid.length+' 次',mean(valid,'online_s')],
    ['最佳在线续航',valid.length?fmtDur(valid.reduce((v,c)=>Math.max(v,c.online_s),0)):'—'],
    ['平均充电时长 · '+charges.length+' 次',mean(charges,'duration_s')]
  ];
}

function exportCycles(rows){
  const keys=['cycle_id','start_at','start_unix','start_level','end_at','end_unix','end_level',
    'duration_s','offline_s','charge_min','quality','note','online_s','kind'];
  function cell(value){
    const s=String(value??'');
    return /[",\r\n]/.test(s)?'"'+s.replaceAll('"','""')+'"':s;
  }
  const lines=rows.map(c=>keys.map(k=>cell(k==='online_s'&&!c.online_recorded?'':c[k])).join(','));
  const csv='\uFEFF'+[keys.join(','),...lines].join('\r\n')+'\r\n';
  const a=document.createElement('a');
  a.href=URL.createObjectURL(new Blob([csv],{type:'text/csv;charset=utf-8'}));
  a.download='cycles-'+dayKey(new Date())+'.csv';
  a.click();
  setTimeout(()=>URL.revokeObjectURL(a.href),1000);
}

function openCycles(selected){
  stopExplorer();
  const controller=new AbortController();
  let curveController,dispose,selectedRow;
  function clearCurve(){
    curveController?.abort();
    dispose?.();
    dispose=null;
  }
  explorerCleanup=()=>{controller.abort();clearCurve();};
  openModal('cycles','周期记录',body=>{
    body.innerHTML='<div id="cycle-list"><div class="cycle-controls">'
      +'<label>结束日期<select id="cyc-period"><option value="all">全部时间</option>'
      +'<option value="3">近 3 个月</option><option value="6">近半年</option>'
      +'<option value="year">按年</option><option value="custom">自定义日期</option></select></label>'
      +'<label hidden>年份<select id="cyc-year"></select></label>'
      +'<label hidden>从<input type="date" id="cyc-from"></label>'
      +'<label hidden>至<input type="date" id="cyc-to"></label>'
      +'<label>类型<select id="cyc-kind"><option value="">全部类型</option>'
      +'<option value="discharge">放电</option><option value="charge">充电</option></select></label>'
      +'<label>质量<select id="cyc-quality"><option value="">全部质量</option></select></label>'
      +'<label>排序<select id="cyc-sort"><option value="desc">最新优先</option>'
      +'<option value="asc">最早优先</option></select></label>'
      +'<button id="cyc-export" disabled>导出筛选结果 CSV</button></div>'
      +'<div id="cyc-stats"></div><div class="stats-line" id="cyc-count" role="status">读取中…</div>'
      +'<div class="cyc-wrap" id="cycle-scroll"><table class="cycle-table"><thead><tr>'
      +'<th>编号</th><th>类型</th><th>开始</th><th>结束</th><th>时长</th><th>在线</th>'
      +'<th>电量</th><th>质量</th></tr></thead><tbody id="m-cyc"></tbody></table></div>'
      +'<div class="cycle-pages"><button id="cyc-prev">上一页</button>'
      +'<span id="cyc-page"></span><button id="cyc-next">下一页</button></div></div>'
      +'<div id="cycle-detail" hidden><button id="cyc-back">← 返回周期列表</button>'
      +'<div id="cyc-meta"></div><div id="cyc-plot"></div></div>';
    const list=$('cycle-list'),detail=$('cycle-detail'),plot=$('cyc-plot');
    const period=$('cyc-period'),year=$('cyc-year'),from=$('cyc-from'),to=$('cyc-to');
    const kind=$('cyc-kind'),quality=$('cyc-quality'),sort=$('cyc-sort');
    const prev=$('cyc-prev'),next=$('cyc-next'),download=$('cyc-export'),table=$('m-cyc');
    const today=businessKey(new Date());
    let all=[],filtered=[],page=0,scroll=0;
    prev.disabled=next.disabled=true;
    // 水平展开新内容，保持表头、筛选项和滚动区域的位置稳定。
    function reveal(el,direction){
      if(reducedMotion.matches)return;
      for(const animation of el.getAnimations())animation.cancel();
      const edge=direction>0?'0 0 0 18%':direction<0?'0 18% 0 0':'0';
      el.animate([{opacity:0,clipPath:'inset('+edge+')'},{opacity:1,clipPath:'inset(0)'}],
        {duration:280,easing:'cubic-bezier(.22,.75,.3,1)'});
    }
    function paint(direction=0){
      const pages=Math.max(1,Math.ceil(filtered.length/PAGE_SIZE));
      const rows=filtered.slice(page*PAGE_SIZE,(page+1)*PAGE_SIZE);
      renderCycles(table,rows,true,showDetail);
      prev.disabled=page===0;
      next.disabled=page+1>=pages;
      $('cyc-page').textContent='第 '+(page+1)+' / '+pages+' 页 · 共 '+filtered.length+' 条';
      $('cycle-scroll').classList.toggle('paged',pages>1);
      $('cycle-scroll').scrollTop=0;
      if(!list.hidden)reveal(table,direction);
    }
    function filter(){
      const height=modalBox.offsetHeight;
      const mode=period.value;
      year.parentElement.hidden=mode!=='year';
      from.parentElement.hidden=to.parentElement.hidden=mode!=='custom';
      let start='',end='';
      if(mode==='custom'){
        start=from.value;
        end=to.value;
      }else if(mode==='year'){
        start=year.value+'-01-01';
        end=year.value+'-12-31';
      }else if(mode!=='all'){
        // 取过去 N 个日历月，月底向目标月份最后一天对齐。
        const month=monthStart(today,-Number(mode));
        const last=shiftDay(monthStart(month,1),-1);
        const same=month.slice(0,8)+today.slice(8);
        start=shiftDay(same>last?last:same,1);
        end=today;
      }
      filtered=all.filter(c=>(!kind.value||kind.value===c.kind)
        &&(!quality.value||quality.value===c.quality)
        &&(!start||c.day>=start)&&(!end||(c.day&&c.day<=end)));
      if(sort.value==='asc')filtered.reverse();
      const stats=$('cyc-stats');
      stats.replaceChildren();
      for(const [label,val] of cycleStats(filtered)){
        const card=document.createElement('div'),key=document.createElement('span'),value=document.createElement('strong');
        key.textContent=label;value.textContent=val;card.append(key,value);stats.append(card);
      }
      $('cyc-count').textContent=start&&end&&start>end?'起始日期不能晚于结束日期':
        '按结束业务日筛选（04:00 起） · 统计仅用起止明确的周期，在线续航含未充满出发的记录 · 点击一行查看曲线';
      download.disabled=!filtered.length;
      page=0;
      paint();
      if(!list.hidden)animateModalHeight(height);
    }
    function showDetail(c){
      const height=modalBox.offsetHeight;
      clearCurve();
      scroll=$('cycle-scroll').scrollTop;
      selectedRow=c.cycle_id;
      list.hidden=true;
      detail.hidden=false;
      $('modal-title').textContent=(c.kind==='charge'?'充电':'放电')+'周期 #'+c.cycle_id;
      body.parentElement.scrollTop=0;
      const level=v=>v==null?'—':v+'%';
      $('cyc-meta').textContent=fmtMDT(c.start_at,true)+' 至 '+fmtMDT(c.end_at,true)
        +' · '+level(c.start_level)+' → '+level(c.end_level)+' · 时长 '+c.duration_text
        +' · 在线 '+(c.online_recorded?c.online_text:'未记录')+' · '+(QL[c.quality]||c.quality);
      plot.textContent='正在读取周期曲线…';
      plot.setAttribute('aria-busy','true');
      if(table.hasChildNodes()){
        reveal(detail,1);
        animateModalHeight(height);
      }
      curveController=new AbortController();
      const {signal}=curveController;
      fetch('/history?cycle='+c.cycle_id+'&max=3500',{signal,cache:'no-store'})
        .then(async r=>{
          if(!r.ok)throw Error('无法读取该周期的起止时间');
          const h=await r.json();
          if(signal.aborted)return;
          if(h.stats.min==null){
            plot.textContent='没有可用的历史采样，周期记录仍保留在账本中。';
            return;
          }
          plot.replaceChildren();
          dispose=mountPeriodCurve(plot,h,null);
        }).catch(e=>{if(!signal.aborted)plot.textContent=e.message;})
        .finally(()=>{
          if(signal.aborted)return;
          const height=modalBox.offsetHeight;
          plot.removeAttribute('aria-busy');
          animateModalHeight(height);
        });
    }
    $('cyc-back').onclick=()=>{
      const height=modalBox.offsetHeight;
      clearCurve();
      $('modal-title').textContent='周期记录';
      detail.hidden=true;
      list.hidden=false;
      reveal(list,-1);
      animateModalHeight(height);
      $('cycle-scroll').scrollTop=scroll;
      table.querySelector('[data-cycle="'+selectedRow+'"] button')?.focus({preventScroll:true});
    };
    prev.onclick=()=>{page--;paint(-1);};
    next.onclick=()=>{page++;paint(1);};
    download.onclick=()=>exportCycles(filtered);
    if(selected)showDetail(selected);
    fetch('/cycles?limit=all',{signal:controller.signal,cache:'no-store'})
      .then(async r=>{
        if(!r.ok)throw Error('读取周期记录失败');
        const data=await r.json();
        if(controller.signal.aborted)return;
        all=data.history.map(c=>({...c,day:cycleDay(c)}));
        const years=new Set(all.map(c=>c.day.slice(0,4)).filter(Boolean));
        years.add(today.slice(0,4));
        for(const y of [...years].sort().reverse())year.add(new Option(y+' 年',y));
        for(const q of new Set(all.map(c=>c.quality).filter(Boolean))){
          quality.add(new Option(QL[q]||q,q));
        }
        from.value=all.at(-1)?.day||today;
        to.value=today;
        list.querySelector('.cycle-controls').onchange=filter;
        filter();
      }).catch(e=>{if(!controller.signal.aborted)$('cyc-count').textContent=e.message;});
  });
}
