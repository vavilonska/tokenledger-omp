import type { AppSettings } from './types';

export type LanguagePreference = AppSettings['language'];

const zhHans: Record<string, string> = {
  'Partial cost estimate': '费用为部分估算',
  'Some usage has unknown model pricing or request speed': '部分用量的模型价格或请求速度未知',
  'Average covers fully priced providers only': '均价仅包含计价完整的服务',
  'No cost data for this period': '此期间暂无费用数据',
  'No cost-per-token data for this period': '此期间暂无每百万 token 费用数据',
  'No token data for this period': '此期间暂无 token 数据',
  '5h plan equiv.': '5 小时订阅用量等值',
  'Weekly plan equiv.': '每周订阅用量等值',
  'Subscription equivalent': '订阅用量等值',
  'Subscription usage equivalent': '订阅用量等值',
  '2,500 credits = $100': '2,500 credit = 100 美元',
  'Shared usage': '共享已用',
  'Suspected non-local usage': '疑似非本机用量',
  'Local credits': '本机 credit 小计',
  'Local plan equiv.': '订阅用量等值',
  'Weekly estimate (local records)': '整周额度估算（按本机记录）',
  'Weekly estimate (historical reference)': '整周额度估算（历史参考）',
  'Weekly estimate (partial pricing)': '整周估算（部分计价）',
  'Local credits ÷ shared usage': '本机用量 ÷ 共享已用比例',
  'Quota readings conflict.': '额度读数存在冲突。',
  'Usage on other devices has not been subtracted. Local records or credit prices may be missing. This is not an official quota.':
    '共享进度未剔除其他设备的用量。本机记录或 credit 价格可能不全，并非官方额度。',
  'No quota reading this cycle.': '本周期无额度观测值。',
  'Based on local records since OMP observed 0%. Shared progress may include other devices. Local records may be incomplete.':
    '从 OMP 观测到 0% 时起，按本机记录估算。共享进度可能包含其他设备的用量，本机记录不保证完整。',
  'Based on local records in this cycle. Shared progress may include other devices. Local records may be incomplete. This is not an official quota.':
    '按本周期已记录的本机用量估算。共享进度可能包含其他设备的用量，本机记录不保证完整，并非官方额度。',
  'Weekly estimate (interval)': '整周额度估算（区间外推）',
  'Weekly estimate (0% start)': '整周额度估算（从 0% 起）',
  'Calculation basis': '计算依据',
  'Interval start': '区间起点',
  'Shared progress': '共享进度',
  'Interval credits ÷ change': '区间用量 ÷ 共享增幅',
  'Local credits ÷ share': '本机用量 ÷ 本机占比',
  Clients: '客户端分布',
  Cutoff: '统计截止',
  'Missing credit prices prevent a weekly estimate.': '缺少部分 credit 价格，暂无法估算整周额度。',
  'Gaps in local activity prevent a weekly estimate.': '本机用量记录有缺口，暂无法估算整周额度。',
  'Shared usage is below the 5% threshold for a weekly estimate. Local activity records also have gaps.':
    '共享进度未达到整周估算所需的 5%，本机用量记录也有缺口。',
  'No 0% start and not enough reliable data yet for an interval estimate.':
    '本周缺少 0% 起点，区间数据暂不足。',
  'Local and other activity overlap, so the weekly quota cannot be estimated.':
    '本机与其他用量混在一起，暂无法估算整周额度。',
  'Conflicting quota readings prevent a weekly estimate.': '额度读数冲突，暂无法估算整周额度。',
  'Waiting for the next quota reading to estimate the week.':
    '需等待下次额度读数才能估算整周额度。',
  'Less than 5% of usage can be attributed to this device.':
    '本机可确认的用量不足 5%，暂不估算整周额度。',
  'No local credit usage to estimate the week.': '暂无可用于估算整周额度的本机 credit 用量。',
  'An unconfirmed jump in shared usage prevents a weekly estimate.':
    '共享用量跳升尚未确认，暂无法估算整周额度。',
  'The time the quota ran out is too uncertain for a weekly estimate.':
    '无法确认额度耗尽时间，暂不估算整周额度。',
  'Not enough reliable data for a weekly estimate.': '可信数据不足，暂无法估算整周额度。',
  'Subscription estimate unavailable': '暂无订阅用量估算',

  Settings: '设置',
  'Settings…': '设置…',
  Customize: '自定义',
  'Customize…': '自定义…',
  Options: '选项',
  'Options menu': '选项菜单',
  Back: '返回',
  Cancel: '取消',
  Close: '关闭',
  Done: '完成',
  Add: '添加',
  Edit: '编辑',
  Save: '保存',
  'Saving…': '正在保存…',
  Remove: '移除',
  'Removing…': '正在移除…',
  'Remove key': '移除密钥',
  Retry: '重试',
  'Retrying…': '正在重试…',
  Configure: '配置',
  Hide: '隐藏',
  'Show more': '显示更多',
  'Show less': '收起',
  Dismiss: '关闭提示',
  'Open options': '打开选项',
  'Share Screenshot': '分享截图',
  'Check for Updates…': '检查更新…',
  'About TokenLedger OMP': '关于 TokenLedger OMP',
  'Quit TokenLedger OMP': '退出 TokenLedger OMP',
  'Open TokenLedger OMP': '打开 TokenLedger OMP',
  'Hide TokenLedger OMP': '隐藏 TokenLedger OMP',
  'Close TokenLedger OMP': '关闭 TokenLedger OMP',
  'Return to Tray Popup': '返回托盘弹窗',
  'Keep Window Open': '保持窗口打开',
  'TokenLedger OMP usage dashboard': 'TokenLedger OMP 用量面板',
  'TokenLedger OMP window controls': 'TokenLedger OMP 窗口控件',
  'Resize panel height': '调整面板高度',
  'Drag to reorder. With a keyboard, use Alt plus Up Arrow or Alt plus Down Arrow.':
    '拖动可调整顺序。使用键盘时，请按 Alt 加上方向键上或方向键下。',
  'Refresh all provider usage': '刷新全部服务用量',
  'Reset all customization': '重置全部自定义项',
  'Reset All Customization': '重置全部自定义项',
  'Reset All Customization?': '重置全部自定义项？',
  'Reset All Settings?': '重置全部设置？',
  'Reset All': '全部重置',
  'Resetting…': '正在重置…',
  "This turns installed providers back on and restores every provider's metric visibility and order.":
    '这会重新启用已安装的服务，并恢复每个服务的指标可见性和排序。',
  'This restores appearance, notifications, shortcuts, updates, panel sizing, provider names, and layout. Provider sign-ins, API keys, and usage history stay in place. This cannot be undone.':
    '这会恢复外观、通知、快捷键、更新、面板尺寸、服务名称和布局。登录信息、API 密钥和用量历史不会被删除。此操作无法撤销。',
  'Private, local usage monitoring for your AI coding tools.':
    '私密、本地运行的 AI 编程工具用量监控器。',
  Version: '版本',
  'Loading TokenLedger OMP…': '正在加载 TokenLedger OMP…',
  'Waiting for first update': '等待首次更新',
  'Next update unavailable': '无法确定下次更新时间',
  'Updating…': '正在更新…',
  'TokenLedger OMP event bridge is unavailable.': 'TokenLedger OMP 事件桥不可用。',
  'TokenLedger OMP backend is unavailable.': 'TokenLedger OMP 后端不可用。',
  'Settings could not be reset.': '无法重置设置。',
  'Settings could not be saved.': '无法保存设置。',
  'Settings could not be saved or reloaded.': '无法保存或重新加载设置。',

  General: '通用',
  Language: '语言',
  'Follow System': '跟随系统',
  English: 'English',
  'Simplified Chinese': '简体中文',
  'Show Total Spend': '显示总花费',
  'Launch at Login': '登录时启动',
  'Global Shortcut': '全局快捷键',
  'Open TokenLedger OMP from anywhere': '在任意位置打开 TokenLedger OMP',
  'Type Shortcut…': '请按快捷键…',
  'Record Shortcut': '录制快捷键',
  'Clear global shortcut': '清除全局快捷键',
  'Activate to record. While recording, press a modifier shortcut to save it, Delete to clear it, or Escape to cancel.':
    '激活后开始录制。录制时按组合快捷键保存，按 Delete 清除，按 Esc 取消。',
  Appearance: '外观',
  'Icon Style': '图标样式',
  Text: '文字',
  Bars: '条形图',
  Theme: '主题',
  System: '系统',
  Light: '浅色',
  Dark: '深色',
  Density: '密度',
  Default: '默认',
  Compact: '紧凑',
  'Reduce Animations': '减少动画',
  'Window Mode': '窗口模式',
  'Tray Popup': '托盘弹窗',
  'Floating Window': '浮动窗口',
  'Panel Height': '面板高度',
  Automatic: '自动',
  Manual: '手动',
  'Time Format': '时间格式',
  Auto: '自动',
  '12-hour': '12 小时制',
  '24-hour': '24 小时制',
  'Usage Display': '用量显示',
  'Show Usage As': '用量显示方式',
  Left: '剩余',
  Used: '已用',
  'Reset Times': '重置时间',
  Countdown: '倒计时',
  'Exact Time': '准确时间',
  'Always Show Pacing': '始终显示用量节奏',
  "Show how you're pacing on every metric, not just ones near their limit":
    '在所有指标上显示用量节奏，而不仅是接近限额的指标',
  Notifications: '通知',
  'Almost Out': '即将用尽',
  'Cutting It Close': '接近用尽',
  'Will Run Out': '预计用尽',
  'Alert when a limit drops below 10% remaining.': '当剩余额度低于 10% 时提醒。',
  'Alert when a limit is projected to finish with little left.': '预计周期结束时剩余很少时提醒。',
  'Alert when a limit is projected to finish before it resets.': '预计在重置前用尽额度时提醒。',
  'Notifications are blocked': '通知已被阻止',
  'Permission is required': '需要通知权限',
  'Enable TokenLedger OMP notifications in system settings.':
    '请在系统设置中启用 TokenLedger OMP 通知。',
  'Allow notifications to receive the alerts selected above.': '允许通知后才能接收上方所选提醒。',
  'Open Settings': '打开设置',
  Allow: '允许',
  Advanced: '高级',
  'Log Level': '日志级别',
  Error: '错误',
  Warning: '警告',
  Info: '信息',
  Debug: '调试',
  'Copy Log Path': '复制日志路径',
  'Reveal in Finder': '在 Finder 中显示',
  'Reveal in File Explorer': '在文件资源管理器中显示',
  'Open Containing Folder': '打开所在文件夹',
  'Reset All Settings…': '重置全部设置…',
  Updates: '更新',
  'Check for Updates Automatically': '自动检查更新',
  'Checking…': '正在检查…',
  "Couldn't copy the log path to the clipboard.": '无法将日志路径复制到剪贴板。',
  "Couldn't reveal the log file.": '无法显示日志文件。',
  'Providers, metrics and menu bar': '服务、指标和菜单栏',
  'Notifications, appearance and more': '通知、外观及更多设置',
  "Choose what's visible and where": '选择显示的内容及位置',
  'Desktop Integration': '桌面集成',

  'Welcome to TokenLedger OMP': '欢迎使用 TokenLedger OMP',
  'We set you up with the AI tools found on your computer. Add or hide providers any time.':
    '已根据本机检测到的 AI 工具完成初始配置。你可以随时添加或隐藏服务。',
  'Open Customize': '打开自定义',
  'Turn on Customize to choose what to show.': '请在“自定义”中选择要显示的内容。',
  'Update Available': '有可用更新',
  'What’s new': '更新内容',
  'Update download': '更新下载',
  'Installing update…': '正在安装更新…',
  'Download interrupted. Retrying…': '下载中断，正在重试…',
  'Downloading update…': '正在下载更新…',
  'Try Again': '重试',
  'Install Update': '安装更新',
  'Download from GitHub': '从 GitHub 下载',
  'View Release': '查看版本',
  Outdated: '数据已过期',
  Refreshing: '正在刷新',
  'Last update time unavailable': '无法获取上次更新时间',
  'Last updated moments ago': '刚刚更新',
  Rename: '重命名',
  'Rename…': '重命名…',
  'Rename Card': '重命名卡片',
  Name: '名称',
  'Leave the name empty to go back to the default.': '名称留空可恢复默认值。',
  'Star for menu bar': '固定到菜单栏',
  Unstar: '从菜单栏取消固定',
  'Starred for menu bar': '已固定到菜单栏',
  'Removed from menu bar': '已从菜单栏移除',
  'Up to 2 stars per provider': '每个服务最多固定 2 项',
  'Always Visible': '始终显示',
  'On Demand': '按需显示',
  'Always Visible metrics': '始终显示的指标',
  'On Demand metrics': '按需显示的指标',
  'Drag metrics here': '将指标拖到这里',
  'Detected on this computer': '已在此计算机上检测到',
  'Not detected on this computer': '未在此计算机上检测到',

  'Total Spend': '总花费',
  'Total Spend Metric': '总花费指标',
  'Total Spend period': '总花费周期',
  Cost: '费用',
  'Cost/MTok': '每百万 token 费用',
  Tokens: 'token',
  Today: '今天',
  Yesterday: '昨天',
  '30 Days': '30 天',
  dollars: '美元',
  billion: '十亿',
  million: '百万',
  thousand: '千',
  tokens: 'token',
  'No token usage yet': '暂无 token 用量',
  'No priced usage yet': '暂无已计价用量',
  'Estimated locally, so it may be off': '根据本地数据估算，可能存在偏差',
  'Estimated locally, so it may differ from billed usage.':
    '根据本地数据估算，可能与账单用量不同。',
  'Estimated value': '估算值',
  'No data': '暂无数据',
  'Usage Trend': '用量趋势',
  'Usage trend chart details': '用量趋势图详情',
  Session: '会话',
  Weekly: '每周',
  'Spark Weekly': 'Spark 每周',
  'Claude Weekly': 'Claude 每周',
  "Today's Usage": '今日用量',
  "Yesterday's Usage": '昨日用量',
  'Last 30 Days': '最近 30 天',
  'Session API Value': '会话 API 正价',
  '5h API Value': '5 小时 API 正价',
  'Weekly API Value': '每周 API 正价',
  'Extra Usage': '额外用量',
  'Rate Limit Resets': '限额重置次数',
  'Credit Limit': '个人积分上限',
  'Live usage paused': '实时用量查询已暂停',
  'Showing the last successful limits': '显示上次成功查询的额度',
  'Ready to retry': '可以重试',
  Credits: '余额',
  credits: '余额',
  available: '可用',
  spent: '已花费',
  'Org Credits': '组织余额',
  'Org Spend': '组织花费',
  'Extra Usage Balance': '额外用量余额',
  Requests: '请求数',
  'Web Searches': '网页搜索',
  'Pay as you go': '按量付费',
  Status: '状态',
  Dashboard: '控制台',
  Activity: '活动',
  'API Keys': 'API 密钥',
  Usage: '用量',
  'From your Codex logs (estimated)': '来自 Codex 日志（估算）',
  'From your Claude usage history (estimated)': '来自 Claude 用量历史（估算）',
  'From your Cursor usage export': '来自 Cursor 用量导出',
  'From your Grok logs (estimated)': '来自 Grok 日志（估算）',
  'Observed Antigravity usage · API list price estimate':
    '本机观测的 Antigravity 用量 · API 正价估算',
  'Cannot read quotas: isolated agy workspace unavailable.': '无法读取额度：agy 隔离目录不可用。',
  'Cannot read quotas: agy CLI not found.': '无法读取额度：未找到 agy 命令行工具。',
  'Automatic agy checks require Windows. Use a statusline snapshot.':
    '仅 Windows 支持自动查询 agy 额度，请使用状态栏快照。',
  'Cannot read quotas: invalid agy CLI path override.': '无法读取额度：自定义 agy 路径无效。',
  'Skipped agy quota check: a managed policy or gateway may apply.':
    '可能存在托管策略或网关，已跳过 agy 额度查询。',
  'Cannot read quotas: agy version check timed out.': '无法读取额度：检查 agy 版本超时。',
  'Cannot verify the agy version. Install the latest stable release.':
    '无法验证 agy 版本，请安装最新稳定版。',
  'Cannot read quotas: agy help check timed out.': '无法读取额度：读取 agy 帮助信息超时。',
  'Cannot verify agy settings support. Check the CLI installation.':
    '无法确认 agy 是否支持设置参数，请检查命令行工具的安装。',
  'Cannot read quotas: agy returned an unusable report.': '无法读取额度：agy 返回的额度报告无效。',
  'The quota windows reported by agy have expired.': 'agy 返回的额度周期已过期。',
  'Cannot read quotas: agy timed out.': '无法读取额度：agy 响应超时。',
  'Cannot read quotas. Check your agy sign-in and access.':
    '无法读取额度，请检查 agy 登录状态和权限。',
  'Neither the statusline nor agy provided usable quotas.': '状态栏快照和 agy 均未提供可用额度。',
  'Locally observed Gemini usage · not account or billing totals':
    '本机观测的 Gemini 用量 · 非账号或账单总额',
  'No local usage observed': '本机暂无用量记录',
  'Awaiting reset time': '等待重置时间',
  'Quota observation unavailable': '无额度观测值',
  'API list price estimate': 'API 正价估算',
  'Quota estimate unavailable': '暂无额度估算',
  'Quota reference (partial pricing)': '额度参考（部分计价）',
  'Local API value ÷ cycle usage': '本机 API 正价 ÷ 本周期已用比例',
  'Only priced requests are included. This is not an official quota.':
    '只计入已知价格的请求，并非官方额度。',
  'Incomplete pricing; no quota estimate.': '计价不完整，不推算额度。',
  'Based on local requests. Other devices or account switches can skew the estimate.':
    '仅依据本机观测到的请求。多设备使用或切换账号可能导致估算偏差。',
  'The server reports quota usage and reset times. Tokens cover only requests observed on this device.':
    '额度用量和重置时间由服务器报告；Token 仅来自本机观测到的请求。',
  'Partial estimate: some usage has unknown model pricing or request speed':
    '部分用量的模型价格或请求速度未知，仅估算已知部分。',
  'Partial estimate: some usage has unknown model pricing or request speed. Shares use tokens.':
    '部分用量的模型价格或请求速度未知，仅估算已知部分。占比按 Token 计算。',
  'Actual reset cycles': '实际重置周期',
  'Reset cycle charts': '重置周期图',
  'Selected cycle': '选中周期',
  'Observed quota consumption (%)': '观测额度消耗（%）',
  'Cycle token usage': '周期 Token 用量',
  Started: '开始',
  Ended: '结束',
  History: '历史',
  'Last observed': '最近观测',
  'Last observed percentage': '最近观测的百分比',
  'Originally scheduled reset': '原定重置时间',
  'Quota observations, not token usage or billing totals.':
    '此处是额度观测，不是 Token 用量或账单金额。',
  'Shared usage is reported by the server. Token counts come from local logs.':
    '共享已用比例来自服务器；Token 数来自本机日志。',
  'Cycle model usage': '周期模型用量',
  'Show cycle model usage': '显示周期模型用量',
  Model: '模型',
  'Token usage': 'Token 用量',
  'Cycle token share': '周期 Token 占比',
  Consumption: '消费金额',
  'Cycle cost share': '周期金额占比',
  partial: '部分',
  'Model cost is unknown.': '模型金额未知。',
  'Model cost is partial or unknown.': '模型金额不完整或未知。',
  'Cycle cost is partial or unknown.': '周期金额不完整或未知。',
  'Cycle cost is unknown.': '周期金额未知。',
  'Cycle cost must be greater than zero.': '周期金额必须大于零。',
  Unknown: '未知',
  'Cache rate': '缓存命中率',
  'Cache read tokens / all prompt tokens; output excluded. Unknown if prompt usage is incomplete.':
    '缓存读取 Token / 全部输入 Token，不含输出；输入用量不完整时显示未知。',
  Unattributed: '未归属',
  'Model usage is unknown for this cycle.': '此周期的模型用量未知。',
  'No model usage in this cycle.': '此周期没有模型用量。',
  'Token shares use cycle tokens. Cost shares require complete cycle costs.':
    'Token 占比以周期 Token 总量为分母；仅在周期金额完整时计算金额占比。',
  Current: '当前',
  used: '已用',
  quota: '额度',
  'quota unavailable': '额度不可用',
  observed: '已观测',
  'Server-observed windows; reset cause is not inferred.': '周期来自服务器观测；不会推断重置原因。',
  'Unknown model found': '发现未知模型',
  'Unknown models found': '发现未知模型',
  'Estimated quota': '估算额度',
  'Will reach limit': '预计达到限额',
  'Sessions start after you send your first message.': '发送第一条消息后才会开始会话周期。',
  'Not started': '尚未开始',
  'This period used a model with unknown pricing': '此周期使用了价格未知的模型',
  'Estimated from local usage data and may differ from billed usage.':
    '根据本地用量数据估算，可能与账单用量不同。',
  'Limit reached': '已达到限额',
  'Reset unavailable': '无法获取重置时间',
  'Expiry times unavailable': '无法获取到期时间',
  'Resets expire in:': '重置卡将在以下时间后到期：',
  'Resets expire:': '重置卡到期时间：',
  'Expiring soon': '即将到期',
  'Reset applied.': '已执行重置。',
  'No active limit needs resetting.': '当前没有需要重置的限额。',
  'This reset is no longer available.': '此重置卡已不可用。',
  'Could not use this reset. Try again.': '无法使用此重置卡，请重试。',
  'Use this reset?': '使用此重置卡？',
  "Immediately reset your usage limits. This can't be undone.":
    '立即重置用量限额。此操作无法撤销。',
  'Use reset': '使用重置卡',
  Use: '使用',
  'No rate limit resets available': '没有可用的限额重置卡',

  'API Key': 'API 密钥',
  'From Your Environment': '来自环境变量',
  'From Config File': '来自配置文件',
  'Saved securely': '已安全保存',
  'Custom Key': '自定义密钥',
  'Paste API key': '粘贴 API 密钥',
  'Hide API key': '隐藏 API 密钥',
  'Show API key': '显示 API 密钥',
  'Remove saved API key': '移除已保存的 API 密钥',
  'Remove saved API key?': '移除已保存的 API 密钥？',
  "The saved key will be removed from secure storage. This can't be undone.":
    '已保存的密钥将从安全存储中移除。此操作无法撤销。',
  'Override With a Custom Key': '使用自定义密钥覆盖',
  'The API key could not be saved.': '无法保存 API 密钥。',
  'The saved API key could not be removed.': '无法移除已保存的 API 密钥。',
  'The system credential store is unavailable.': '系统凭据存储不可用。',
};

let preference: LanguagePreference = 'system';
let detectedSystemLanguage: 'en' | 'zh-CN' =
  typeof navigator !== 'undefined' && /^zh(?:-|$)/i.test(navigator.language) ? 'zh-CN' : 'en';
let observer: MutationObserver | null = null;
const originalText = new WeakMap<Text, string>();
const originalAttributes = new WeakMap<Element, Map<string, string>>();
const translatedAttributes = ['aria-label', 'data-tooltip', 'title', 'placeholder'] as const;

export function resolvedLanguage(value: LanguagePreference = preference): 'en' | 'zh-CN' {
  if (value === 'english') return 'en';
  if (value === 'simplifiedChinese') return 'zh-CN';
  return detectedSystemLanguage;
}

export function translate(source: string, language = resolvedLanguage()): string {
  if (language !== 'zh-CN' || !source) return source;
  const match = source.match(/^(\s*)([\s\S]*?)(\s*)$/);
  if (!match) return source;
  const [, leading, value, trailing] = match;
  return `${leading}${translateValue(value)}${trailing}`;
}

function translateValue(value: string): string {
  const exact = zhHans[value];
  if (exact) return exact;
  const normalized = value.replace(/\s+/g, ' ').trim();
  const normalizedExact = zhHans[normalized];
  if (normalizedExact) return normalizedExact;
  if (value.includes('\n')) return value.split('\n').map(translateValue).join('\n');
  if (value.includes(' · ')) return value.split(' · ').map(translateValue).join(' · ');

  const replacements: Array<[RegExp, (...parts: string[]) => string]> = [
    [/^(.+) logs$/, (clients) => `${clients} 日志`],
    [/^(.+) pp$/, (amount) => `${amount} 个百分点`],
    [/^(.+) shared$/, (amount) => `共享已用 ${translateValue(amount)}`],
    [/^(.+) local$/, (amount) => `本机 ${translateValue(amount)}`],
    [
      /^(Observed quota consumption \(%\)|Cycle token usage): (.+)$/,
      (label, amount) => `${translateValue(label)}：${translateValue(amount)}`,
    ],
    [/^(.+) – Current$/, (start) => `${start} – 当前`],
    [/^(.+) – now$/, (start) => `${start} – 现在`],
    [/^Next update in (\d+)m$/, (amount) => `${amount} 分钟后更新`],
    [/^Next update in (\d+)s$/, (amount) => `${amount} 秒后更新`],
    [/^Last updated (\d+)m ago$/, (amount) => `${amount} 分钟前更新`],
    [
      /^Last updated (\d+)h(?: (\d+)m)? ago$/,
      (hours, minutes) => `${hours} 小时${minutes ? ` ${minutes} 分钟` : ''}前更新`,
    ],
    [
      /^TokenLedger OMP (.+) is ready to download\.$/,
      (version) => `TokenLedger OMP ${version} 已可下载。`,
    ],
    [
      /^TokenLedger OMP (.+) is up to date\.$/,
      (version) => `TokenLedger OMP ${version} 已是最新版本。`,
    ],
    [/^TokenLedger OMP (.+) is available\.$/, (version) => `TokenLedger OMP ${version} 已发布。`],
    [/^Downloading update… (\d+)%$/, (percent) => `正在下载更新… ${percent}%`],
    [/^Refresh (.+)$/, (name) => `刷新 ${name}`],
    [/^Hide (.+)$/, (name) => `隐藏 ${name}`],
    [/^Move (.+)$/, (name) => `移动 ${translateValue(name)}`],
    [/^Enable (.+)$/, (name) => `启用 ${name}`],
    [/^Customize (.+)$/, (name) => `自定义 ${name}`],
    [/^Pin (.+)$/, (name) => `固定 ${translateValue(name)}`],
    [/^Unpin (.+)$/, (name) => `取消固定 ${translateValue(name)}`],
    [/^Show (.+)$/, (name) => `显示 ${translateValue(name)}`],
    [/^Drag (.+) to reorder$/, (name) => `拖动 ${name} 进行排序`],
    [/^Configure (.+)$/, (name) => `配置 ${name}`],
    [/^Retrying in about (\d+) minutes?$/, (minutes) => `约 ${minutes} 分钟后重试`],
    [/^Retrying (.+)$/, (name) => `正在重试 ${name}`],
    [/^Retry (.+)$/, (name) => `重试 ${name}`],
    [/^Reset (.+)$/, (name) => `重置 ${name}`],
    [/^Name for (.+)$/, (name) => `${name} 的名称`],
    [/^(.+) provider$/, (name) => `${name} 服务`],
    [/^(\d+) metrics$/, (amount) => `${amount} 个指标`],
    [/^(.+) options$/, (name) => `${translateValue(name)}选项`],
    [/^(.+) model usage$/, (name) => `${translateValue(name)}模型用量`],
    [/^(.+) usage$/, (name) => `${name} 用量`],
    [/^(.+) reset cycle history$/, (name) => `${translateValue(name)}重置周期历史`],
    [/^(.+) quota history$/, (name) => `${translateValue(name)}额度历史`],
    [/^(.+) details$/, (name) => `${translateValue(name)}详情`],
    [/^(.+), opens in browser$/, (name) => `${translateValue(name)}，在浏览器中打开`],
    [/^Only includes (.+?)(?:\.)?$/, (names) => `仅包含 ${names.replaceAll(' and ', '、')}。`],
    [/^Share (.+) Screenshot$/, (name) => `分享${translateValue(name)}截图`],
    [/^Use reset expiring (.+)$/, (time) => `使用将于 ${time} 到期的重置卡`],
    [/^(\d+) available$/, (amount) => `${amount} 个可用`],
    [/^(.+): (\d+) available$/, (name, amount) => `${translateValue(name)}：${amount} 个可用`],
    [/^≈(\$[\d,.]+[KMBT]?) reference$/, (amount) => `额度参考 ≈${amount}`],
    [/^Quota reference: (.+)$/, (amount) => `额度参考：${amount}`],
    [/^~(.+) quota$/, (amount) => `额度约 ${amount}`],
    [/^(.+) quota$/, (name) => `${translateValue(name)}额度`],
    [/^(.+) credits used$/, (amount) => `已用 ${amount} 积分`],
    [/^(.+) partial$/, (amount) => `${amount}（部分）`],
    [/^(.+) used$/, (amount) => `已用 ${translateValue(amount)}`],
    [/^(.+)% observed$/, (amount) => `已观测 ${amount}%`],
    [/^(.+) tokens$/, (amount) => `${amount} token`],
    [/^(.+) credits$/, (amount) => `${amount} 余额`],
    [
      /^(.+) requests (left|used)$/,
      (amount, state) => `${amount} 次请求${state === 'left' ? '剩余' : '已用'}`,
    ],
    [/^(.+) (left|spent)$/, (amount, state) => `${state === 'left' ? '剩余' : '已花费'} ${amount}`],
    [/^(.+)% (left|used)$/, (amount, state) => `${state === 'left' ? '剩余' : '已用'} ${amount}%`],
    [/^~(.+)% spare$/, (amount) => `预计剩余约 ${amount}%`],
    [/^Estimated quota: (.+)$/, (amount) => `估算额度：${amount}`],
    [/^Server quota used: (.+)%$/, (amount) => `服务器报告已用额度：${amount}%`],
    [
      /^Inferred from (.+)% used; model mix affects this estimate$/,
      (amount) => `根据已用 ${amount}% 推算；模型组合会影响估算结果`,
    ],
    [/^peak (.+) tokens$/, (amount) => `峰值 ${amount} token`],
    [
      /^30-day token chart\. Peak (.+) tokens on (.+)\.$/,
      (amount, date) => `30 天 token 图。峰值 ${amount}，日期 ${date}。`,
    ],
    [/^Resets in (.+)$/, (duration) => `${duration} 后重置`],
    [/^Resets soon$/, () => '即将重置'],
    [/^Resets today at (.+)$/, (time) => `今天 ${time} 重置`],
    [/^Resets tomorrow at (.+)$/, (time) => `明天 ${time} 重置`],
    [/^Resets (.+) at (.+)$/, (day, time) => `${day} ${time} 重置`],
    [/^Limit in (.+)$/, (duration) => `${duration} 后达到限额`],
    [/^Limit soon$/, () => '即将达到限额'],
    [/^~(.+)% left at reset$/, (amount) => `重置时预计剩余约 ${amount}%`],
    [/^~(.+)% used at reset$/, (amount) => `重置时预计已用约 ${amount}%`],
    [/^~(.+)% over limit at reset$/, (amount) => `重置时预计超出限额约 ${amount}%`],
  ];

  for (const [pattern, replacement] of replacements) {
    const match = value.match(pattern);
    if (match) return replacement(...match.slice(1));
  }
  return value;
}

export function setLanguagePreference(value: LanguagePreference) {
  preference = value;
  if (typeof document === 'undefined') return;
  document.documentElement.lang = resolvedLanguage(value);
  applyTree(document.documentElement);
}

export function setSystemLanguage(value: 'en' | 'zh-CN') {
  detectedSystemLanguage = value;
  if (preference === 'system') setLanguagePreference(preference);
}

export function installLocalization() {
  if (typeof document === 'undefined' || observer) return () => undefined;
  document.documentElement.lang = resolvedLanguage();
  applyTree(document.documentElement);
  observer = new MutationObserver((mutations) => {
    for (const mutation of mutations) {
      if (mutation.type === 'characterData') applyText(mutation.target as Text);
      if (mutation.type === 'attributes')
        applyAttribute(mutation.target as Element, mutation.attributeName!);
      for (const node of mutation.addedNodes) applyTree(node);
    }
  });
  observer.observe(document.documentElement, {
    subtree: true,
    childList: true,
    characterData: true,
    attributes: true,
    attributeFilter: [...translatedAttributes],
  });
  return () => {
    observer?.disconnect();
    observer = null;
  };
}

function applyTree(root: Node) {
  if (root.nodeType === Node.TEXT_NODE) applyText(root as Text);
  if (root instanceof Element) {
    for (const attribute of translatedAttributes) applyAttribute(root, attribute);
  }
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT | NodeFilter.SHOW_TEXT);
  let node = walker.nextNode();
  while (node) {
    if (node.nodeType === Node.TEXT_NODE) applyText(node as Text);
    else if (node instanceof Element) {
      for (const attribute of translatedAttributes) applyAttribute(node, attribute);
    }
    node = walker.nextNode();
  }
}

function applyText(node: Text) {
  const current = node.data;
  let source = originalText.get(node);
  if (source === undefined || (current !== source && current !== translate(source, 'zh-CN'))) {
    source = current;
    originalText.set(node, source);
  }
  const next = translate(source);
  if (next !== current) node.data = next;
}

function applyAttribute(element: Element, attribute: string) {
  const current = element.getAttribute(attribute);
  if (current === null) return;
  let sources = originalAttributes.get(element);
  if (!sources) {
    sources = new Map();
    originalAttributes.set(element, sources);
  }
  let source = sources.get(attribute);
  if (source === undefined || (current !== source && current !== translate(source, 'zh-CN'))) {
    source = current;
    sources.set(attribute, source);
  }
  const next = translate(source);
  if (next !== current) element.setAttribute(attribute, next);
}
