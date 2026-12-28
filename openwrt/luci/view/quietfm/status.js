'use strict';
'require view';
'require fs';
'require poll';
'require ui';

function fmtBytes(n) {
	n = Number(n) || 0;
	var units = ['B', 'KB', 'MB', 'GB', 'TB'];
	var i = 0;
	while (n >= 1024 && i < units.length - 1) {
		n /= 1024;
		i++;
	}
	return (i === 0 ? String(Math.round(n)) : n.toFixed(n >= 100 ? 1 : 2)) + ' ' + units[i];
}

function fmtUptime(secs) {
	var s = Math.max(0, Math.floor(Number(secs) || 0));
	var d = Math.floor(s / 86400);
	var h = Math.floor((s % 86400) / 3600);
	var m = Math.floor((s % 3600) / 60);
	if (d > 0) return d + '天 ' + h + '时 ' + m + '分';
	if (h > 0) return h + '时 ' + m + '分';
	return m + '分 ' + (s % 60) + '秒';
}

function fetchStatus() {
	return fs.exec_direct('/usr/bin/quietfm-ctl', ['status']).then(function(res) {
		try {
			return JSON.parse(res || '{}');
		} catch (e) {
			return { running: false, port: 8090, status: null };
		}
	}).catch(function() {
		return { running: false, port: 8090, status: null };
	});
}

function kvRow(label, value) {
	return E('div', { 'class': 'tr' }, [
		E('div', { 'class': 'td left', 'style': 'width:34%;font-weight:600;' }, label),
		E('div', { 'class': 'td left' }, value)
	]);
}

function renderStatusContent(data) {
	var running = !!(data && data.running);
	var port = (data && data.port) || 8090;
	var st = (data && data.status) || null;
	var r = (st && st.router) || null;
	var pg = (st && st.thumb_pregen) || {};

	var badge = E('span', {
		'style': 'display:inline-block;padding:2px 10px;border-radius:999px;font-weight:600;font-size:12px;' +
			(running ? 'background:#16a34a22;color:#16a34a;' : 'background:#dc262622;color:#dc2626;')
	}, running ? (st && st.syncing ? '运行中（索引同步中）' : '运行中') : '已停止');

	var overviewRows = [
		kvRow('运行状态', badge),
		kvRow('服务端口', String(port) + (r && r.bind ? ' (' + r.bind + ')' : ''))
	];

	if (r) {
		var memTotal = (r.sys_mem_total_kb || 0) * 1024;
		var memAvail = (r.sys_mem_avail_kb || 0) * 1024;
		var memUsed = Math.max(0, memTotal - memAvail);
		var memPct = memTotal > 0 ? Math.min(100, Math.round((memUsed / memTotal) * 100)) : 0;
		var hwText = r.hw_vaapi ? 'VA-API 核显硬解可用' : (st.transcode ? 'CPU 软解 (libx264)' : '仅直接串流');
		var activePlay = (r.active_streams || 0) + (r.active_hls || 0);
		var pgState = !pg.enabled ? '未启用' : (pg.running ? '闲时生成中' : (pg.cap_reached ? '已达容量上限' : (pg.completed ? '已全部预生成' : '闲时待命')));

		overviewRows.push(
			kvRow('版本 / PID', 'v' + (r.version || '—') + ' / PID ' + (r.pid || '—')),
			kvRow('服务运行时长', fmtUptime(r.service_uptime_secs) + '（自身内存 ' + fmtBytes((r.process_rss_kb || 0) * 1024) + '）'),
			kvRow('路由器负载 / 运行时长', (r.load_avg || '—') + '（' + (r.cpu_cores || 1) + ' 核） · 系统已运行 ' + fmtUptime(r.sys_uptime_secs)),
			kvRow('路由器内存', memTotal > 0 ? (fmtBytes(memUsed) + ' / ' + fmtBytes(memTotal) + ' (' + memPct + '%)，可用 ' + fmtBytes(memAvail)) : '—'),
			kvRow('视频硬解与转码', hwText + ' · 活跃转码 ' + activePlay + '（直推 ' + (r.active_streams || 0) + ' / HLS ' + (r.active_hls || 0) + '）· 当前连接 ' + (r.active_conns || 0)),
			kvRow('文件索引统计', (st.total_files || 0).toLocaleString() + ' 文件 · ' + (st.total_dirs || 0).toLocaleString() + ' 目录 · 总大小 ' + fmtBytes(st.total_size || 0)),
			kvRow('根层 Merkle Hash', (st.root_hash || '—').slice(0, 16) + '（根目录 ' + (st.root || '/mnt') + '）'),
			kvRow('闲时封面预生成', pgState + '（' + (pg.cached || 0) + '/' + (pg.total || 0) + '，缓存 ' + fmtBytes(pg.cache_bytes || 0) + ' / ' + fmtBytes(pg.max_bytes || 0) + '）')
		);
	} else if (running) {
		overviewRows.push(kvRow('详情', '服务进程已启动，正在初始化 HTTP 接口…'));
	}

	var nodes = [
		E('div', { 'class': 'cbi-section' }, [
			E('h3', {}, '运行状态'),
			E('div', { 'class': 'table' }, overviewRows)
		])
	];

	if (r && Array.isArray(r.mounts) && r.mounts.length > 0) {
		var mountRows = [
			E('div', { 'class': 'tr table-titles' }, [
				E('div', { 'class': 'th' }, '挂载路径'),
				E('div', { 'class': 'th' }, '已用 / 总容量'),
				E('div', { 'class': 'th' }, '可用空间'),
				E('div', { 'class': 'th' }, '使用率')
			])
		];
		r.mounts.forEach(function(m) {
			mountRows.push(E('div', { 'class': 'tr' }, [
				E('div', { 'class': 'td' }, m.mount === '/' ? '/ (系统盘)' : m.mount),
				E('div', { 'class': 'td' }, fmtBytes(m.used_bytes) + ' / ' + fmtBytes(m.total_bytes)),
				E('div', { 'class': 'td' }, fmtBytes(m.avail_bytes)),
				E('div', { 'class': 'td' }, [
					E('div', { 'style': 'display:flex;align-items:center;gap:8px;' }, [
						E('div', { 'style': 'flex:1;min-width:80px;height:8px;background:#8883;border-radius:999px;overflow:hidden;' }, [
							E('div', { 'style': 'height:100%;width:' + (m.used_pct || 0) + '%;background:#2563eb;' })
						]),
						E('span', {}, (m.used_pct || 0) + '%')
					])
				])
			]));
		});
		nodes.push(E('div', { 'class': 'cbi-section' }, [
			E('h3', {}, '挂载存储容量'),
			E('div', { 'class': 'table' }, mountRows)
		]));
	}

	if (r && Array.isArray(r.usb_io) && r.usb_io.length > 0) {
		var usbRows = [
			E('div', { 'class': 'tr table-titles' }, [
				E('div', { 'class': 'th' }, '设备 / 挂载点'),
				E('div', { 'class': 'th' }, 'USB 规格'),
				E('div', { 'class': 'th' }, '实时读 / 写'),
				E('div', { 'class': 'th' }, '带宽上限占比'),
				E('div', { 'class': 'th' }, 'I/O 繁忙度 (util)')
			])
		];
		r.usb_io.forEach(function(u) {
			var mbps = Number(u.usb_speed_mbps) || 0;
			var spec = mbps <= 480 ? 'USB 2.0 480M' : (mbps <= 5000 ? 'USB 3.0 5G' : (mbps <= 10000 ? 'USB 3.2 10G' : 'USB 3.2 20G+'));
			var bwPct = Number(u.bw_pct) || 0;
			var utilPct = Number(u.io_util_pct) || 0;
			var barColor = bwPct >= 90 ? '#dc2626' : (bwPct >= 70 ? '#d97706' : '#2563eb');
			usbRows.push(E('div', { 'class': 'tr' }, [
				E('div', { 'class': 'td' }, (u.mount || ('/dev/' + u.dev)) + ' (' + u.dev + ')'),
				E('div', { 'class': 'td' }, spec),
				E('div', { 'class': 'td' }, '读 ' + fmtBytes(u.read_bps || 0) + '/s · 写 ' + fmtBytes(u.write_bps || 0) + '/s'),
				E('div', { 'class': 'td' }, [
					E('div', { 'style': 'display:flex;align-items:center;gap:8px;' }, [
						E('div', { 'style': 'flex:1;min-width:80px;height:8px;background:#8883;border-radius:999px;overflow:hidden;' }, [
							E('div', { 'style': 'height:100%;width:' + bwPct + '%;background:' + barColor + ';' })
						]),
						E('span', {}, bwPct + '%')
					])
				]),
				E('div', { 'class': 'td' }, utilPct + '%')
			]));
		});
		nodes.push(E('div', { 'class': 'cbi-section' }, [
			E('h3', {}, 'USB 磁盘 I/O 实时吞吐'),
			E('div', { 'class': 'table' }, usbRows)
		]));
	}

	return nodes;
}

return view.extend({
	load: function() {
		return fetchStatus();
	},

	render: function(initialData) {
		var statusBox = E('div', { 'id': 'quietfm-status-box' }, renderStatusContent(initialData));
		var currentPort = (initialData && initialData.port) || 8090;

		function refreshNow() {
			return fetchStatus().then(function(d) {
				if (d && d.port) currentPort = d.port;
				statusBox.innerHTML = '';
				renderStatusContent(d).forEach(function(el) { statusBox.appendChild(el); });
			});
		}

		function runAction(action, label) {
			return fs.exec_direct('/usr/bin/quietfm-ctl', [action]).then(function() {
				ui.addNotification(null, E('p', {}, 'QuietFM: 已执行「' + label + '」'), 'info');
				setTimeout(refreshNow, 900);
			}).catch(function(err) {
				ui.addNotification(null, E('p', {}, '操作失败: ' + String(err)), 'error');
			});
		}

		poll.add(refreshNow, 3);

		var actionBar = E('div', { 'class': 'cbi-section', 'style': 'display:flex;flex-wrap:wrap;gap:8px;align-items:center;' }, [
			E('button', {
				'class': 'btn cbi-button cbi-button-apply',
				'click': function() {
					window.open(window.location.protocol + '//' + window.location.hostname + ':' + currentPort + '/', '_blank', 'noopener');
				}
			}, '打开 QuietFM 网页'),
			E('button', {
				'class': 'btn cbi-button cbi-button-action',
				'click': ui.createHandlerFn(this, function() { return runAction('sync', '增量同步'); })
			}, '增量同步'),
			E('button', {
				'class': 'btn cbi-button cbi-button-positive',
				'click': ui.createHandlerFn(this, function() { return runAction('start', '启动服务'); })
			}, '启动'),
			E('button', {
				'class': 'btn cbi-button cbi-button-neutral',
				'click': ui.createHandlerFn(this, function() { return runAction('restart', '重启服务'); })
			}, '重启'),
			E('button', {
				'class': 'btn cbi-button cbi-button-negative',
				'click': ui.createHandlerFn(this, function() { return runAction('stop', '停止服务'); })
			}, '停止')
		]);

		return E('div', { 'class': 'cbi-map' }, [
			E('h2', {}, 'QuietFM 文件管理器'),
			E('div', { 'class': 'cbi-map-descr' }, '轻量级多盘静默 Web 文件管理器（Merkle Hash 增量索引、VA-API 核显硬解与闲时封面预生成）。'),
			actionBar,
			statusBox
		]);
	},

	handleSaveApply: null,
	handleSave: null,
	handleReset: null
});
