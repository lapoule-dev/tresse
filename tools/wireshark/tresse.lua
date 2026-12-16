-- Wireshark dissector for tresse (ADR 0027).
--
-- Reads the tresse header of datagrams on UDP port 51820 and the trace
-- records of the session (tresse_core::trace) on UDP port 51821, in a
-- capture written by tresse (tresse_relay::pcap) or taken on an interface.
--
--   wireshark -X lua_script:tools/wireshark/tresse.lua capture.pcapng
--   tshark -X lua_script:tools/wireshark/tresse.lua -r capture.pcapng \
--     -Y tresse -T fields -e tresse.path_id -e tresse.path_seq
--
-- Another port: -o tresse.port:<n>.

local tresse = Proto("tresse", "tresse")
local trace = Proto("tresse_trace", "tresse trace record")

local kinds = { [0] = "data", [1] = "control", [2] = "compact data", [3] = "hop envelope" }
local classes = { [0] = "ctrl", [1] = "rt", [2] = "bulk", [3] = "stripe" }
local frames = {
  [0x01] = "PATH_CHALLENGE", [0x02] = "PATH_RESPONSE", [0x03] = "PATH_STATUS",
  [0x04] = "KEEPALIVE", [0x05] = "CLOSE", [0x06] = "NACK", [0x07] = "FEC_REPAIR",
  [0x08] = "POP_HANDOVER", [0x09] = "PATH_ABANDON", [0x0A] = "PATH_PREFERENCE",
  [0x0B] = "PATH_CREDIT", [0x0C] = "MTU_PROBE", [0x0D] = "MTU_ACK",
  [0x10] = "NODE_HELLO", [0x11] = "HANDSHAKE",
  [0x12] = "PATH_PROPERTIES", [0x13] = "ROUTE_ADVERT", [0x14] = "ROUTE_SETUP",
  [0x15] = "ROUTE_TEARDOWN", [0x16] = "TOKEN", [0x17] = "REVOKE", [0x18] = "RECEIPT",
}

local f = tresse.fields
f.version = ProtoField.uint8("tresse.version", "Version", base.DEC, nil, 0xF0)
f.kind = ProtoField.uint8("tresse.kind", "Kind", base.DEC, kinds, 0x0F)
f.flags = ProtoField.uint8("tresse.flags", "Flags", base.HEX)
f.protected = ProtoField.bool("tresse.flags.protected", "Already protected", 8, nil, 0x01)
f.duplicate = ProtoField.bool("tresse.flags.duplicate", "Duplicate", 8, nil, 0x02)
f.probe = ProtoField.bool("tresse.flags.probe", "Probe", 8, nil, 0x04)
f.key_phase = ProtoField.bool("tresse.flags.key_phase", "Key phase", 8, nil, 0x08)
f.path_id = ProtoField.uint8("tresse.path_id", "Path", base.DEC)
f.class = ProtoField.uint8("tresse.class", "Class", base.DEC, classes)
f.session = ProtoField.uint32("tresse.session", "Session", base.HEX)
f.path_seq = ProtoField.uint32("tresse.path_seq", "Path sequence", base.DEC)
f.global_seq = ProtoField.uint32("tresse.global_seq", "Global sequence", base.DEC)
f.ts_tx = ProtoField.uint32("tresse.ts_tx", "Sent at (µs, sender clock)", base.DEC)
f.flow_label = ProtoField.uint16("tresse.flow_label", "Flow label", base.HEX)
f.frag = ProtoField.uint8("tresse.frag", "Fragment", base.HEX)
f.ptype = ProtoField.uint8("tresse.ptype", "Payload type", base.DEC)
f.mac = ProtoField.bytes("tresse.mac", "Header MAC")
f.frame = ProtoField.uint8("tresse.frame", "First frame", base.HEX, frames)
f.payload_len = ProtoField.uint32("tresse.payload_len", "Payload on the wire, bytes", base.DEC)

tresse.prefs.port = Pref.uint("UDP port", 51820, "UDP port of tresse datagrams")

function tresse.dissector(buf, pinfo, tree)
  if buf:len() < 24 then return 0 end
  local kind = buf(0, 1):bitfield(4, 4)
  if buf(0, 1):bitfield(0, 4) ~= 1 or kind > 3 then return 0 end
  pinfo.cols.protocol = "tresse"
  local compact = kind == 2
  local hlen = compact and 24 or 32
  if buf:len() < hlen then return 0 end
  local t = tree:add(tresse, buf(0, hlen))
  t:add(f.version, buf(0, 1))
  t:add(f.kind, buf(0, 1))
  local fl = t:add(f.flags, buf(1, 1))
  fl:add(f.protected, buf(1, 1)); fl:add(f.duplicate, buf(1, 1))
  fl:add(f.probe, buf(1, 1)); fl:add(f.key_phase, buf(1, 1))
  t:add(f.path_id, buf(2, 1))
  t:add(f.session, buf(4, 4))
  local class, seq, gseq
  if compact then
    class = buf(3, 1):bitfield(0, 4)
    t:add(f.class, buf(3, 1), class)
    t:add(f.ptype, buf(3, 1), buf(3, 1):bitfield(4, 4))
    seq, gseq = buf(8, 2):uint(), buf(10, 2):uint()
    t:add(f.path_seq, buf(8, 2)):append_text(" (low 16 bits)")
    t:add(f.global_seq, buf(10, 2)):append_text(" (low 16 bits)")
    t:add(f.ts_tx, buf(12, 2), buf(12, 2):uint() * 128):append_text(" (units of 128 µs)")
    t:add(f.flow_label, buf(14, 2))
    t:add(f.mac, buf(16, 8))
  else
    class = buf(3, 1):uint()
    t:add(f.class, buf(3, 1))
    seq, gseq = buf(8, 4):uint(), buf(12, 4):uint()
    t:add(f.path_seq, buf(8, 4))
    t:add(f.global_seq, buf(12, 4))
    t:add(f.ts_tx, buf(16, 4))
    t:add(f.flow_label, buf(20, 2))
    t:add(f.frag, buf(22, 1))
    t:add(f.ptype, buf(23, 1))
    t:add(f.mac, buf(24, 8))
  end
  -- The length on the wire, even when the capture kept the header only.
  local wire = buf:reported_len() - hlen
  t:add(f.payload_len, wire):set_generated()
  local what = kinds[kind]
  if kind == 1 and buf:len() > hlen then
    t:add(f.frame, buf(hlen, 1))
    what = frames[buf(hlen, 1):uint()] or what
  end
  pinfo.cols.info = string.format("path %d %s %s seq %d global %d, %d bytes",
    buf(2, 1):uint(), classes[class] or "?", what, seq, gseq, wire)
  return buf:len()
end

-- Trace records: 16 bytes, little-endian.

local states = { [0] = "Probing", [1] = "Active", [2] = "Suspect", [3] = "Standby", [4] = "Closed" }
local reasons = { [0] = "-", [1] = "out of service", [2] = "window", [3] = "queue guard",
  [4] = "pace", [5] = "free, passed over" }
local record_kinds = {
  [1] = "path state", [2] = "path sample", [3] = "path RTT", [4] = "path delay",
  [5] = "path pace", [8] = "refusal", [9] = "ECF wait", [10] = "peer clock",
  [11] = "path MTU",
  [15] = "host pause",
}

local r = trace.fields
r.t = ProtoField.uint32("tresse_trace.t_us", "Host clock, µs", base.DEC)
r.kind = ProtoField.uint8("tresse_trace.kind", "Kind", base.DEC, record_kinds)
r.path = ProtoField.uint8("tresse_trace.path", "Path", base.DEC)
r.a = ProtoField.uint16("tresse_trace.a", "a", base.DEC)
r.b = ProtoField.uint32("tresse_trace.b", "b", base.DEC)
r.c = ProtoField.uint32("tresse_trace.c", "c", base.DEC)
r.from = ProtoField.string("tresse_trace.from", "From")
r.to = ProtoField.string("tresse_trace.to", "To")
r.bw = ProtoField.uint32("tresse_trace.bandwidth_kbps", "Bandwidth estimate, kbit/s", base.DEC)
r.in_flight = ProtoField.uint32("tresse_trace.in_flight", "In flight, bytes", base.DEC)
r.in_service = ProtoField.bool("tresse_trace.in_service", "In service for striped traffic")
r.srtt = ProtoField.uint32("tresse_trace.srtt_us", "Smoothed RTT, µs", base.DEC)
r.rttvar = ProtoField.uint32("tresse_trace.rttvar_us", "RTT variance, µs", base.DEC)
r.loss = ProtoField.uint16("tresse_trace.loss_4096", "Loss, per 4096", base.DEC)
r.queue = ProtoField.int32("tresse_trace.queue_us", "Queue delay, µs", base.DEC)
r.rel = ProtoField.int32("tresse_trace.relative_delay_us", "Relative delay, µs", base.DEC)
r.window = ProtoField.uint32("tresse_trace.stripe_window", "Stripe window, bytes", base.DEC)
r.pace = ProtoField.uint32("tresse_trace.pacing_kbps", "Pacing rate, kbit/s", base.DEC)
r.backlog = ProtoField.uint32("tresse_trace.backlog", "Backlog, bytes", base.DEC)
r.why = ProtoField.string("tresse_trace.why", "Why")
r.pause = ProtoField.uint32("tresse_trace.pause_us", "Pause, µs", base.DEC)
r.offset = ProtoField.uint32("tresse_trace.clock_offset_us", "Peer clock minus ours, µs (mod 2^32)", base.DEC)
r.skew = ProtoField.int32("tresse_trace.clock_skew_ppb", "Peer clock skew, ppb", base.DEC)

function trace.dissector(buf, pinfo, tree)
  if buf:len() < 16 then return 0 end
  pinfo.cols.protocol = "tresse-trace"
  local t = tree:add(trace, buf(0, 16))
  local kind, path = buf(4, 1):uint(), buf(5, 1):uint()
  local a, b, c = buf(6, 2):le_uint(), buf(8, 4):le_uint(), buf(12, 4):le_uint()
  t:add_le(r.t, buf(0, 4)); t:add(r.kind, buf(4, 1)); t:add(r.path, buf(5, 1))
  t:add_le(r.a, buf(6, 2)); t:add_le(r.b, buf(8, 4)); t:add_le(r.c, buf(12, 4))
  local name = record_kinds[kind] or ("kind " .. kind)
  local info = name
  if kind == 1 then
    local from, to = states[a % 16] or "?", states[math.floor(a / 16) % 16] or "?"
    t:add(r.from, buf(6, 2), from); t:add(r.to, buf(6, 2), to)
    t:add_le(r.queue, buf(8, 4))
    info = string.format("path %d: %s -> %s", path, from, to)
  elseif kind == 2 then
    t:add_le(r.bw, buf(8, 4)); t:add_le(r.in_flight, buf(12, 4))
    t:add(r.in_service, buf(6, 2), math.floor(a / 2) % 2 == 1)
    info = string.format("path %d: %d kbit/s, %d bytes in flight, %s", path, b, c,
      states[math.floor(a / 256) % 16] or "?")
  elseif kind == 3 then
    t:add_le(r.loss, buf(6, 2)); t:add_le(r.srtt, buf(8, 4)); t:add_le(r.rttvar, buf(12, 4))
    info = string.format("path %d: srtt %d µs, rttvar %d µs, loss %d/4096", path, b, c, a)
  elseif kind == 4 then
    t:add_le(r.queue, buf(8, 4)); t:add_le(r.rel, buf(12, 4))
    info = string.format("path %d: queue %d µs, relative delay %d µs", path,
      buf(8, 4):le_int(), buf(12, 4):le_int())
  elseif kind == 5 then
    t:add_le(r.window, buf(8, 4)); t:add_le(r.pace, buf(12, 4))
    info = string.format("path %d: stripe window %d bytes, pace %d kbit/s", path, b, c)
  elseif kind == 8 then
    local why = {}
    for slot = 0, 7 do
      local code = math.floor(b / 16 ^ slot) % 16
      if code ~= 0 then why[#why + 1] = string.format("path %d %s", slot, reasons[code] or code) end
    end
    local text = table.concat(why, "; ")
    t:add(r.why, buf(8, 4), text)
    info = string.format("refused %d bytes, backlog %d KiB: %s", c, a, text)
  elseif kind == 9 then
    t:add_le(r.backlog, buf(8, 4))
    info = string.format("path %d waits for path %d, backlog %d bytes", path, a, b)
  elseif kind == 10 then
    t:add_le(r.offset, buf(8, 4))
    if a == 1 then
      t:add_le(r.skew, buf(12, 4))
      info = string.format("peer clock +%d µs, skew %d ppb", b, buf(12, 4):le_int())
    else
      info = string.format("peer clock +%d µs", b)
    end
  elseif kind == 11 then
    info = string.format("path %d carries %d bytes (was %d), sent back to the base %d times",
      path, a, buf(12, 4):le_uint(), b)
  elseif kind == 15 then
    t:add_le(r.pause, buf(8, 4))
    info = string.format("host paused %d µs", b)
  end
  pinfo.cols.info = info
  return 16
end

local udp = DissectorTable.get("udp.port")
udp:add(51820, tresse)
udp:add(51821, trace)

function tresse.prefs_changed()
  udp:add(tresse.prefs.port, tresse)
end
