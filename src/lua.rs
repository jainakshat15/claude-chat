//! Every multi-key change is one Lua script, so Redis applies it atomically:
//! a crash or a dropped connection can never leave a message half delivered.
//!
//! Key layout (prefix `sb:`)
//!   seq                    int   global message sequence
//!   agent:{id}             hash  identity, status card, busy flag
//!   agents                 zset  id -> last seen (ms)
//!   name:{name}            str   session name -> agent id
//!   session:{owner}:{s}    str   Claude session id -> agent id
//!   room:{name}            hash  topic, notes, owner, secret, paused
//!   room:{name}:members    set   agent ids
//!   room:{name}:log        zset  seq -> message JSON
//!   room:{name}:context    hash  entry name -> JSON
//!   room:{name}:pads       hash  scratchpad name -> JSON
//!   room:{name}:todos      hash  number -> JSON
//!   room:{name}:activity   zset  revision -> "revision|agent id|what changed"
//!   member_of:{id}         set   rooms a session is in
//!   ip:{what}:{ip}:{hour}  int   per-address limits
//!   rooms                  zset  name -> last activity (ms)
//!   dm:{a}:{b}:log         zset  seq -> message JSON (a < b)
//!   inbox:{id}             zset  seq -> one marker character + message JSON
//!   lease:{id}             hash  seq -> lease expiry (ms)

pub const REGISTER: &str = r#"
local P='sb:'
local machine,sid,prev,base,newid,now,ttl=ARGV[1],ARGV[2],ARGV[3],ARGV[4],ARGV[5],ARGV[6],tonumber(ARGV[7])
local sk=P..'session:'..machine..':'..sid
local id=redis.call('GET',sk)
if id and redis.call('EXISTS',P..'agent:'..id)==1 then return {id,'existing'} end
if prev~='' and prev~=sid then
  local pk=P..'session:'..machine..':'..prev
  local pid=redis.call('GET',pk)
  if pid and redis.call('EXISTS',P..'agent:'..pid)==1 then
    redis.call('SET',sk,pid,'EX',ttl) redis.call('DEL',pk)
    redis.call('HSET',P..'agent:'..pid,'sid',sid)
    return {pid,'rebound'}
  end
end
if ARGV[8]=='0' then return {'','absent'} end
local name=base
local i=1
while true do
  local holder=redis.call('GET',P..'name:'..name)
  if not holder or redis.call('EXISTS',P..'agent:'..holder)==0 then break end
  i=i+1
  name=base..'-'..i
end
redis.call('SET',P..'name:'..name,newid,'EX',ttl)
redis.call('HSET',P..'agent:'..newid,'name',name,'machine',machine,'sid',sid,'created',now,'busy','0','streak','0')
redis.call('EXPIRE',P..'agent:'..newid,ttl)
redis.call('SET',sk,newid,'EX',ttl)
redis.call('ZADD',P..'agents',now,newid)
redis.call('ZREMRANGEBYSCORE',P..'agents','-inf',tonumber(now)-ttl*1000)
return {newid,'created'}
"#;

pub const RENAME: &str = r#"
local P='sb:'
local id,name=ARGV[1],ARGV[2]
local holder=redis.call('GET',P..'name:'..name)
if holder and holder~=id and redis.call('EXISTS',P..'agent:'..holder)==1 then return 0 end
local old=redis.call('HGET',P..'agent:'..id,'name')
if old and old~=name and redis.call('GET',P..'name:'..old)==id then redis.call('DEL',P..'name:'..old) end
redis.call('SET',P..'name:'..name,id,'EX',ARGV[3])
redis.call('HSET',P..'agent:'..id,'name',name)
return 1
"#;

pub const CREATE_ROOM: &str = r#"
local P='sb:'
local name,owner,topic,secret,now,ttl,maxrooms=ARGV[1],ARGV[2],ARGV[3],ARGV[4],ARGV[5],tonumber(ARGV[6]),tonumber(ARGV[7])
local k=P..'room:'..name
if redis.call('EXISTS',k)==1 then return 'exists' end
redis.call('ZREMRANGEBYSCORE',P..'rooms','-inf',tonumber(now)-ttl*1000)
if redis.call('ZCARD',P..'rooms')>=maxrooms then return 'full' end
redis.call('DEL',k..':members',k..':log',k..':context',k..':pads',k..':todos',k..':activity')
redis.call('HSET',k,'topic',topic,'notes','','owner',owner,'secret',secret,'paused','0','created',now)
redis.call('SADD',k..':members',owner)
redis.call('SADD',P..'member_of:'..owner,name) redis.call('EXPIRE',P..'member_of:'..owner,ttl)
redis.call('EXPIRE',k,ttl) redis.call('EXPIRE',k..':members',ttl)
redis.call('ZADD',P..'rooms',now,name)
return 'ok'
"#;

/// One answer for a wrong secret and a missing room, so rooms cannot be probed.
pub const JOIN_ROOM: &str = r#"
local P='sb:'
local name,id,secret,max=ARGV[1],ARGV[2],ARGV[3],tonumber(ARGV[4])
local k=P..'room:'..name
local want=redis.call('HGET',k,'secret')
if not want or want~=secret then return 'denied' end
if redis.call('SISMEMBER',k..':members',id)==1 then return 'already' end
for _,m in ipairs(redis.call('SMEMBERS',k..':members')) do
  if redis.call('EXISTS',P..'agent:'..m)==0 then redis.call('SREM',k..':members',m) end
end
if redis.call('SCARD',k..':members')>=max then return 'full' end
redis.call('SADD',k..':members',id)
redis.call('SADD',P..'member_of:'..id,name) redis.call('EXPIRE',P..'member_of:'..id,ARGV[5])
local ttl=redis.call('TTL',k) if ttl>0 then redis.call('EXPIRE',k..':members',ttl) end
return 'joined'
"#;

/// Returns {status, seq, recipient ids...}. Nothing is written unless every check passes.
pub const SEND: &str = r#"
local P='sb:'
local from,room,msg,dedupe,dedupe_ttl,now=ARGV[1],ARGV[2],ARGV[3],ARGV[4],ARGV[5],ARGV[6]
local per_min,auto_max,cap,log_cap,ttl=tonumber(ARGV[7]),tonumber(ARGV[8]),tonumber(ARGV[9]),tonumber(ARGV[10]),tonumber(ARGV[11])
-- ARGV[12...]: the only recipients, when the message is not for a whole room.

local dk=P..'dedupe:'..from..':'..dedupe
local prev=redis.call('GET',dk)
if prev then return {'duplicate',prev} end

local recips,logs={},{}
if room~='' then
  local k=P..'room:'..room
  if redis.call('EXISTS',k)==0 then return {'missing','0'} end
  if redis.call('SISMEMBER',k..':members',from)==0 then return {'not_member','0'} end
  if redis.call('HGET',k,'paused')=='1' then return {'paused','0'} end
  for _,m in ipairs(redis.call('SMEMBERS',k..':members')) do
    if redis.call('EXISTS',P..'agent:'..m)==0 then redis.call('SREM',k..':members',m)
    elseif m~=from then recips[#recips+1]=m end
  end
  logs[1]=k..':log'
else
  for i=12,#ARGV do
    local r=ARGV[i]
    if redis.call('EXISTS',P..'agent:'..r)==0 then return {'missing','0'} end
    recips[#recips+1]=r
    local a,b=from,r if b<a then a,b=b,a end
    logs[#logs+1]=P..'dm:'..a..':'..b..':log'
  end
end

local rk,ak=P..'rate:'..from..':'..math.floor(tonumber(now)/60000),P..'auto:'..from
if tonumber(redis.call('GET',rk) or '0')>=per_min then return {'rate','0'} end
if tonumber(redis.call('GET',ak) or '0')>=auto_max then return {'loop','0'} end
redis.call('INCR',rk) redis.call('EXPIRE',rk,120)
redis.call('INCR',ak) redis.call('EXPIRE',ak,3600)

local seq=redis.call('INCR',P..'seq')
redis.call('SET',dk,seq,'EX',dedupe_ttl)
for _,log in ipairs(logs) do
  redis.call('ZADD',log,seq,msg)
  redis.call('ZREMRANGEBYRANK',log,0,-(log_cap+1))
  redis.call('EXPIRE',log,ttl)
end
if room~='' then
  for _,s in ipairs({'',':members',':context',':pads',':todos',':activity'}) do redis.call('EXPIRE',P..'room:'..room..s,ttl) end
  redis.call('ZADD',P..'rooms',now,room)
end
local out={'sent',tostring(seq)}
for _,r in ipairs(recips) do
  local ik=P..'inbox:'..r
  redis.call('ZADD',ik,seq,'M'..msg)
  local over=redis.call('ZCARD',ik)-cap
  if over>0 then
    redis.call('ZREMRANGEBYRANK',ik,0,over-1)
    redis.call('HINCRBY',P..'agent:'..r,'dropped',over)
  end
  redis.call('EXPIRE',ik,ttl)
  out[#out+1]=r
end
return out
"#;

/// Leases messages: {total_waiting, seq, member, redelivered, seq, member, redelivered, ...}.
/// A lease that is never acknowledged expires and the message is delivered again.
pub const TAKE: &str = r#"
local P='sb:'
local id,now,lease,max_n,max_chars=ARGV[1],tonumber(ARGV[2]),tonumber(ARGV[3]),tonumber(ARGV[4]),tonumber(ARGV[5])
local ik,lk=P..'inbox:'..id,P..'lease:'..id
local all=redis.call('ZRANGE',ik,0,-1,'WITHSCORES')
local out={'0','0','','0','0'} local used,n,waiting,next=0,0,0,0
local leases={} local h=redis.call('HGETALL',lk)
for i=1,#h,2 do leases[h[i]]=tonumber(h[i+1]) end
-- Oldest first. The first character of an entry is a type marker and not part of the message.
for i=1,#all,2 do
  local m,seq=all[i],all[i+1]
  local l=leases[seq] or 0
  if l<=now then
    local len=#m+220
    if waiting==0 and n<max_n and (n==0 or used+len<=max_chars) then
      used=used+len n=n+1
      redis.call('HSET',lk,seq,now+lease)
      if next==0 or now+lease<next then next=now+lease end
      out[#out+1]=seq out[#out+1]=m out[#out+1]=(l>0) and '1' or '0'
    else
      waiting=waiting+1 out[2]=seq
      if waiting==1 then out[3]=string.sub(m,2) end
    end
  elseif next==0 or l<next then next=l end
end
if n>0 then
  redis.call('EXPIRE',lk,2592000)
  local d=redis.call('HGET',P..'agent:'..id,'dropped')
  if d then redis.call('HDEL',P..'agent:'..id,'dropped') out[5]=d end
end
out[1]=tostring(waiting) out[4]=string.format('%.0f',next)
return out
"#;

/// Defines left(id,now): {waiting and unleased, highest such seq, oldest such message, when the next lease runs out or 0}
macro_rules! left {
    () => {
        r#"
local function left(id,now)
  local all=redis.call('ZRANGE','sb:inbox:'..id,0,-1,'WITHSCORES')
  if #all==0 then return {'0','0','','0'} end
  local leases={} local h=redis.call('HGETALL','sb:lease:'..id)
  for i=1,#h,2 do leases[h[i]]=tonumber(h[i+1]) end
  local n,hi,first,next=0,'0','',0
  for i=1,#all,2 do
    local l=leases[all[i+1]] or 0
    if l<=now then
      n=n+1 hi=all[i+1]
      if first=='' then first=string.sub(all[i],2) end
    elseif next==0 or l<next then next=l end
  end
  return {tostring(n),hi,first,string.format('%.0f',next)}
end
"#
    };
}


/// Acknowledges messages this session actually leased. `through` confirms every
/// leased message up to a cursor; otherwise the listed sequence numbers.
pub const ACK: &str = concat!(left!(), r#"
local P='sb:'
local id,through,now=ARGV[1],tonumber(ARGV[2]),tonumber(ARGV[3])
local ik,lk=P..'inbox:'..id,P..'lease:'..id
local n=0
local function drop(seq) if redis.call('HDEL',lk,seq)==1 then n=n+redis.call('ZREMRANGEBYSCORE',ik,seq,seq) end end
if through>0 then
  for _,seq in ipairs(redis.call('HKEYS',lk)) do if tonumber(seq)<=through then drop(seq) end end
end
for i=4,#ARGV do drop(ARGV[i]) end
local out=left(id,now) out[5]=tostring(n)
return out
"#);

pub const PENDING: &str = concat!(left!(), r#"
return left(ARGV[1],tonumber(ARGV[2]))
"#);

/// Changes one shared item, only if it is still what the caller read. An empty new value deletes it.
pub const BOARD_CHANGE: &str = r#"
local P='sb:'
local room,id,kind,field,old,new,max,ttl,now,what=ARGV[1],ARGV[2],ARGV[3],ARGV[4],ARGV[5],ARGV[6],tonumber(ARGV[7]),ARGV[8],ARGV[9],ARGV[10]
local k=P..'room:'..room
if redis.call('SISMEMBER',k..':members',id)==0 or redis.call('EXISTS',k)==0 then return 'not_member' end
local h=k..':'..kind
if (redis.call('HGET',h,field) or '')~=old then return 'conflict' end
if new=='' then redis.call('HDEL',h,field)
else
  if old=='' and redis.call('HLEN',h)>=max then return 'full' end
  redis.call('HSET',h,field,new)
end
local rev=redis.call('HINCRBY',k,'rev',1)
redis.call('ZADD',k..':activity',rev,rev..'|'..id..'|'..what)
redis.call('ZREMRANGEBYRANK',k..':activity',0,-51)
for _,s in ipairs({'',':members',':log',':context',':pads',':todos',':activity'}) do redis.call('EXPIRE',k..s,ttl) end
redis.call('ZADD',P..'rooms',now,room)
return 'ok'
"#;

/// What others changed in this session's rooms since it last looked: {room, count, newest lines..., ''} per room.
pub const BOARD_NEWS: &str = r#"
local P='sb:'
local id,max=ARGV[1],tonumber(ARGV[2])
local out={}
for _,room in ipairs(redis.call('SMEMBERS',P..'member_of:'..id)) do
  local k=P..'room:'..room
  local rev=tonumber(redis.call('HGET',k,'rev') or '0')
  local seen=tonumber(redis.call('HGET',P..'agent:'..id,'seen:'..room) or '0')
  if rev>seen and redis.call('SISMEMBER',k..':members',id)==1 then
    local new={}
    for _,e in ipairs(redis.call('ZRANGEBYSCORE',k..':activity','('..seen,'+inf')) do
      local _,_,who,what=string.find(e,'^%d+|([^|]*)|(.*)$')
      if who and who~=id then new[#new+1]=what end
    end
    if #new>0 then
      out[#out+1]=room out[#out+1]=tostring(#new)
      for i=math.max(1,#new-max+1),#new do out[#out+1]=new[i] end
      out[#out+1]=''
    end
    redis.call('HSET',P..'agent:'..id,'seen:'..room,rev)
  end
end
return out
"#;
