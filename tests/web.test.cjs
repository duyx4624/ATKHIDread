// node --test tests/web.test.cjs。模拟表单、网络和时间，不连接实际服务。
const test = require('node:test');
const assert = require('node:assert/strict');
const vm = require('node:vm');
const fs = require('node:fs');
const path = require('node:path');
const script = name => fs.readFileSync(path.join(__dirname, '../web', name), 'utf8');
const explore = script('explore.js');
const index = script('index.js').split('const modal=')[0];

test('自启状态未知时禁用控件，保存普通设置不提交关闭自启', async () => {
  const auto = {type: 'checkbox', dataset: {key: 'autostart'}, labels: [{lastChild: {}}]};
  const tray = {type: 'checkbox', dataset: {key: 'tray'}};
  const ui = {save: {}, msg: {}, f: {addEventListener(k, fn) { this[k] = fn; }}};
  let status, sent;
  const page = vm.createContext({
    document: {
      querySelector: q => q.includes('autostart') ? auto : null,
      getElementById: id => ui[id], querySelectorAll: () => [auto, tray], addEventListener() {}
    },
    AbortController, setTimeout, clearTimeout,
    async fetch(url, options) {
      assert.equal(url, '/api/config');
      if (options.method === 'POST') sent = JSON.parse(options.body);
      return {ok: true, json: async () => ({
        ok: true, restarting: false, tray: true, autostart: status,
        autostart_error: status === null ? '读取开机自启失败：拒绝访问' : null
      })};
    }
  });
  vm.runInContext(index, page);
  page.toast = () => {};
  for (status of [true, null, false]) {
    await page.loadConfig();
    assert.equal(auto.disabled, status === null);
    assert.equal(auto.indeterminate, status === null);
    assert.equal(auto.checked, status === true);
    await ui.f.submit({preventDefault() {}});
    if (status === null) {
      assert.match(auto.labels[0].lastChild.textContent, /状态未知/);
      assert.match(ui.msg.textContent, /拒绝访问/);
      assert.deepEqual(sent, {tray: true});
    } else {
      assert.deepEqual(sent, {tray: true, autostart: status});
    }
  }
});

test('业务周日均包含已经开始的闲置日，排除未来日期', async () => {
  const ui = {};
  let week;
  const page = vm.createContext({
    document: {
      getElementById: id => ui[id] ??= {addEventListener() {}},
      querySelectorAll: () => [], addEventListener() {}
    },
    AbortSignal,
    fetch: async url => ({ok:true,json: async () => url === '/week' ? week : {days: [], stats: {}}})
  });
  vm.runInContext(explore + '\n' + index, page);
  for (const fn of ['renderInsights', 'drawCurve', 'fitOn', 'renderDaily', 'drawWeek', 'hourLabel']) {
    page[fn] = () => {};
  }
  const days = Array.from({length: 7}, (_, i) => ({
    date: page.shiftDay('2026-12-21', i), total_s: i === 0 ? 25200 : 0
  }));
  for (const [time, count] of [
    ['21T04:00', 1], ['22T03:59', 1], ['22T04:00', 2], ['24T12:00', 4], ['27T23:59', 7]
  ]) {
    const today = page.businessKey(new Date('2026-12-' + time));
    week = {days, today, total_s: 25200, range: {}};
    await page.loadPanels();
    assert.ok(ui['week-sum'].textContent.includes('每天平均 ' + page.fmtDur(25200 / count)));
    assert.equal(page.weekAverage(week), 25200 / count);
  }
  week = {days: days.map(d => ({...d, total_s: 0})), today: '2026-12-24', total_s: 0, range: {}};
  await page.loadPanels();
  assert.ok(ui['week-sum'].textContent.includes('每天平均 0m'));
  assert.equal(page.weekAverage({days: [], today: '2026-12-21', total_s: 0}), 0);
});

const restart = {ok: true, restarting: true, started_unix: 100};
async function submit(post, health = []) {
  let now = 0, calls = 0, done = false;
  const timers = new Map();
  const ui = {save: {}, msg: {}, f: {addEventListener(event, fn) { this[event] = fn; }}};
  const page = vm.createContext({
    document: {getElementById: id => ui[id], querySelectorAll: () => [], addEventListener() {}},
    AbortController, performance: {now: () => now},
    setTimeout(fn, delay) { timers.set(fn, now + delay); return fn; },
    clearTimeout: fn => timers.delete(fn),
    async fetch(url, {signal}) {
      const reply = url === '/api/config' ? post : health[calls++] ?? 'hang';
      const hang = () => new Promise((_, reject) => {
        signal?.addEventListener('abort', () => reject(signal.reason));
      });
      if (reply === 'hang') return hang();
      if (reply === 'offline') throw new Error('offline');
      return {ok: reply !== 503, json: reply === 'body' ? hang : async () => reply};
    }
  });
  vm.runInContext(index, page);
  page.toast = page.refreshDashboard = () => {};
  const task = ui.f.submit({preventDefault() {}}).finally(() => { done = true; });
  assert.equal(ui.save.disabled, true);
  // 每次推进到最近的定时器，留出机会让 fetch 和 json 的微任务执行完。
  while (!done) {
    await new Promise(setImmediate);
    if (done) break;
    const first = [...timers].sort((a, b) => a[1] - b[1])[0];
    assert.ok(first && first[1] <= 27000, '不能无限等待');
    const [fn, at] = first;
    timers.delete(fn);
    now = at;
    fn();
  }
  await task;
  assert.equal(ui.save.disabled, false);
  assert.equal(timers.size, 0);
  return {calls, now, message: ui.msg.innerHTML || ui.msg.textContent};
}

test('保存超时和保存失败不轮询重启', async () => {
  const stalled = await submit('hang');
  assert.equal(stalled.now, 12000);
  assert.equal(stalled.calls, 0);
  assert.match(stalled.message, /可能已保存/);
  assert.equal((await submit({ok: false, error: '无法监听'})).message, '无法监听');
  assert.equal((await submit({ok: true, restarting: false})).calls, 0);
});

test('重启期间挂起、断开、503 和旧实例均可重试，只有新实例可确认', async () => {
  const result = await submit(restart, [
    'hang', 'body', 'offline', 503, {ok: true, started_unix: 100, uptime_s: 1},
    {ok: true, started_unix: 101}
  ]);
  assert.equal(result.calls, 6);
  assert.equal(result.now, 6 * 600 + 2 * 2000);
  assert.equal(result.message, '已生效');
});

test('持续无响应时整体等待有上限，保留已保存提示', async () => {
  const result = await submit(restart);
  assert.ok(result.calls > 1 && result.now <= 15000);
  assert.match(result.message, /已保存.*未确认/);
});

test('变更地址不轮询旧地址', async () => {
  const result = await submit({...restart, next_url: 'http://127.0.0.1:8740/'});
  assert.equal(result.calls, 0);
  assert.match(result.message, /已保存.*8740.*确认/);
});

test('隐藏时停止轮询，前台按采样、离线状态和业务日刷新，失败后重试', async () => {
  let time = new Date('2026-12-21T03:55:00').getTime(), polls = 0, loads = 0;
  const document = {hidden:true, querySelectorAll:()=>[], addEventListener(){},
    getElementById:()=>({addEventListener(){}})};
  const b = {updated_at:'first',link:{state:'online'}};
  const page = vm.createContext({document,b,Date:class extends Date {static now(){return time;}}});
  vm.runInContext(explore + '\n' + index + '\nbatteryStatus=b;',page);
  page.loadStatus = async () => {polls++;};
  page.loadPanels = async () => ++loads !== 2;
  await page.refreshDashboard();
  assert.equal(polls,0);
  document.hidden=false;
  await page.refreshDashboard();
  time+=60000;
  await page.refreshDashboard();
  assert.equal(loads,1);
  b.updated_at='second';
  await page.refreshDashboard();
  assert.equal(loads,2);
  time+=60000;
  await page.refreshDashboard();
  assert.equal(loads,3);
  b.link.state='offline';
  b.charge={start_at:'2026-12-21T02:00:00'};
  await page.refreshDashboard();
  assert.equal(loads,4);
  time+=180000;
  await page.refreshDashboard();
  assert.equal(loads,5);
  vm.runInContext('forcePanels=true',page);
  await page.refreshDashboard();
  assert.equal(loads,6);
  // 离线期间仍可能归档充电周期，且备份状态、滚动窗口独立于采样变化。
  b.charge=null;
  await page.refreshDashboard();
  assert.equal(loads,7);
  time+=299000;
  await page.refreshDashboard();
  assert.equal(loads,7);
  time+=1000;
  await page.refreshDashboard();
  assert.equal(loads,8);
});

test('设备诊断按采样结果显隐，校验各字段并仅提交匹配参数', async () => {
  const ui = {};
  const get = id => ui[id] ??= {
    addEventListener(k, fn) { this[k] = fn; }, setAttribute() {}, focus() {}
  };
  const page = vm.createContext({
    document: {getElementById: get, querySelectorAll: () => [], addEventListener() {}}
  });
  vm.runInContext(index, page);
  const panel = get('diagnosis');
  for (const reason of [undefined, null]) {
    page.renderDiagnosis(reason);
    assert.equal(panel.hidden, true);
  }
  for (const [reason, title, hint] of [
    ['no_match', '未找到匹配的 HID 接口', /接收器或 USB 数据线/],
    ['open_failed', '无法打开匹配的 HID 接口', /占用/],
    ['no_valid_reply', '设备未返回有效电量', /移动鼠标唤醒/]
  ]) {
    page.renderDiagnosis(reason);
    assert.equal(panel.hidden, false);
    assert.equal(get('diagnosis-title').textContent, title);
    assert.match(get('diagnosis-help').textContent, hint);
  }
  let sent;
  page.saveConfig = body => { sent = JSON.parse(JSON.stringify(body)); };
  const submit = () => get('hid-form').submit({preventDefault() {}});
  get('hid-vid').value = 'GG';
  get('hid-pids').value = '1111,,2222';
  get('hid-usage_page').value = '10000';
  submit();
  assert.equal(sent, undefined);
  for (const key of ['vid', 'pids', 'usage_page']) assert.ok(get('error-'+key).textContent);
  get('hid-vid').value = '0x373B';
  get('hid-pids').value = '11D9， 11E7';
  get('hid-usage_page').value = 'FF02';
  submit();
  assert.deepEqual(sent, {vid:'0x373B', pids:['11D9','11E7'], usage_page:'FF02'});
  page.renderDiagnosis(null);
  assert.equal(panel.hidden, true);
});

test('页脚和异常入口共用诊断弹窗，导入、校验、试读与启用分离', async () => {
  const html = script('index.html');
  assert.match(html, /原始帧<\/a>\s*<button[^>]*id="diagnosis-footer"/);
  assert.match(html, /<details id="protocol-options">/);
  const ui = {};
  const get = id => ui[id] ??= {
    addEventListener(k, fn) { this[k] = fn; },
    showModal() { this.open = true; }, close() { this.open = false; }
  };
  const page = vm.createContext({
    document: {getElementById: get, querySelectorAll: () => [], addEventListener() {}}, Blob
  });
  vm.runInContext(index, page);
  page.renderDiagnosis(null, 75);
  assert.equal(get('diagnosis').hidden, true);
  get('diagnosis-footer').click();
  assert.equal(get('diagnosis-dialog').open, true);
  get('diagnosis-close').click();
  page.renderDiagnosis('no_match');
  get('diagnosis').click();
  assert.equal(get('diagnosis-dialog').open, true);
  const example = script('../protocol.example.json');
  const calls = [];
  let reply = {ok:true};
  page.timedJson = async (path, options) => {
    calls.push(path);
    assert.deepEqual(JSON.parse(options.body), JSON.parse(example));
    return reply;
  };
  let saved;
  page.saveConfig = body => { saved = JSON.parse(JSON.stringify(body)); };
  page.setupProtocol({protocol:'atk', protocol_example:example, hid_target:'373B', instance:101});
  const el = key => get('protocol-'+key);
  el('mode').value = 'custom';
  el('mode').onchange();
  el('file').files = [new Blob([example])];
  await el('file').onchange();
  assert.equal(el('json').value, example);
  assert.deepEqual(calls, []);
  await el('validate').onclick();
  assert.deepEqual(calls, ['/api/protocol/validate']);
  assert.equal(el('save').disabled, true);
  reply = {ok:false,error:'没有收到应答'};
  await el('trial').onclick();
  assert.match(el('msg').textContent, /没有收到应答/);
  assert.equal(saved, undefined);
  assert.equal(el('save').disabled, true);
  reply = {ok:true,level:0,wired:false};
  await el('trial').onclick();
  assert.equal(calls.at(-1), '/api/protocol/trial?instance=101');
  assert.match(el('msg').textContent, /0%/);
  assert.equal(el('save').disabled, false);
  await el('save').onclick();
  assert.deepEqual(saved, {protocol:JSON.parse(example)});
  const post = page.timedJson;
  page.timedJson = async () => ({protocol:'atk',instance:102,hid_target:'FF02'});
  await vm.runInContext('refreshProtocol(false)', page);
  assert.equal(el('json').value, example);
  assert.equal(el('save').disabled, true);
  assert.match(el('target').textContent, /FF02/);
  page.timedJson = post;
  await el('trial').onclick();
  assert.equal(calls.at(-1), '/api/protocol/trial?instance=102');
  el('json').value = '{';
  el('json').oninput();
  assert.equal(el('save').disabled, true);
  await el('trial').onclick();
  assert.equal(calls.length, 4);
  assert.match(el('msg').textContent, /配置错误/);
  el('mode').value = 'atk';
  el('mode').onchange();
  await el('save').onclick();
  assert.deepEqual(saved, {protocol:'atk'});
});
