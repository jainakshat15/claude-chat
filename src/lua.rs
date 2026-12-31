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
//!   member_of:{id}         set   rooms a session is in
//!   ip:{what}:{ip}:{hour}  int   per-address limits
//!   rooms                  zset  name -> last activity (ms)
//!   dm:{a}:{b}:log         zset  seq -> message JSON (a < b)
//!   inbox:{id}             zset  seq -> 'U'|'Q' + message JSON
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
redis.call('DEL',k..':members',k..':log')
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
local from,kind,dest,msg,urgent,dedupe,dedupe_ttl,now=ARGV[1],ARGV[2],ARGV[3],ARGV[4],ARGV[5],ARGV[6],ARGV[7],ARGV[8]
local per_min,urg_hour,auto_max,cap,log_cap,ttl=tonumber(ARGV[9]),tonumber(ARGV[10]),tonumber(ARGV[11]),tonumber(ARGV[12]),tonumber(ARGV[13]),tonumber(ARGV[14])
local mention={} local mentions=0
for i=15,#ARGV do mention[ARGV[i]]=true mentions=mentions+1 end

local dk=P..'dedupe:'..from..':'..dedupe
local prev=redis.call('GET',dk)
if prev then return {'duplicate',prev} end

local recips,log={}
if kind=='room' then
  local k=P..'room:'..dest
  if redis.call('EXISTS',k)==0 then return {'missing','0'} end
  if redis.call('SISMEMBER',k..':members',from)==0 then return {'not_member','0'} end
  if redis.call('HGET',k,'paused')=='1' then return {'paused','0'} end
  for _,m in ipairs(redis.call('SMEMBERS',k..':members')) do
    if redis.call('EXISTS',P..'agent:'..m)==0 then redis.call('SREM',k..':members',m)
    elseif m~=from then recips[#recips+1]=m end
  end
  log=k..':log'
else
  if redis.call('EXISTS',P..'agent:'..dest)==0 then return {'missing','0'} end
  recips[1]=dest
  local a,b=from,dest if b<a then a,b=b,a end
  log=P..'dm:'..a..':'..b..':log'
end

local minute=math.floor(tonumber(now)/60000) local hour=math.floor(tonumber(now)/3600000)
local rk,uk,ak=P..'rate:'..from..':'..minute,P..'urgent:'..from..':'..hour,P..'auto:'..from
if tonumber(redis.call('GET',rk) or '0')>=per_min then return {'rate','0'} end
if urgent=='1' and tonumber(redis.call('GET',uk) or '0')>=urg_hour then return {'urgent_quota','0'} end
if tonumber(redis.call('GET',ak) or '0')>=auto_max then return {'loop','0'} end
redis.call('INCR',rk) redis.call('EXPIRE',rk,120)
if urgent=='1' then redis.call('INCR',uk) redis.call('EXPIRE',uk,7200) end
redis.call('INCR',ak) redis.call('EXPIRE',ak,3600)

local seq=redis.call('INCR',P..'seq')
redis.call('SET',dk,seq,'EX',dedupe_ttl)
redis.call('ZADD',log,seq,msg)
redis.call('ZREMRANGEBYRANK',log,0,-(log_cap+1))
redis.call('EXPIRE',log,ttl)
if kind=='room' then
  redis.call('EXPIRE',P..'room:'..dest,ttl) redis.call('EXPIRE',P..'room:'..dest..':members',ttl)
  redis.call('ZADD',P..'rooms',now,dest)
end
local out={'sent',tostring(seq)}
for _,r in ipairs(recips) do
  local ik=P..'inbox:'..r
  local flag='Q' if urgent=='1' and (mentions==0 or mention[r]) then flag='U' end
  redis.call('ZADD',ik,seq,flag..msg)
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
local id,now,lease,urgent_only,max_n,max_chars=ARGV[1],tonumber(ARGV[2]),tonumber(ARGV[3]),ARGV[4],tonumber(ARGV[5]),tonumber(ARGV[6])
local ik,lk=P..'inbox:'..id,P..'lease:'..id
local all=redis.call('ZRANGE',ik,0,-1,'WITHSCORES')
local out={'0'} local used,n,waiting=0,0,0
for pass=1,2 do
  local flag=(pass==1) and 'U' or 'Q'
  if pass==1 or urgent_only=='0' then
    for i=1,#all,2 do
      local m,seq=all[i],all[i+1]
      if string.sub(m,1,1)==flag then
        local l=tonumber(redis.call('HGET',lk,seq) or '0')
        if l<=now then
          local len=#m+220
          if n<max_n and (n==0 or used+len<=max_chars) then
            used=used+len n=n+1
            redis.call('HSET',lk,seq,now+lease)
            out[#out+1]=seq out[#out+1]=m out[#out+1]=(l>0) and '1' or '0'
          else waiting=waiting+1 end
        end
      end
    end
  end
end
if n>0 then redis.call('EXPIRE',lk,2592000) end
out[1]=tostring(waiting)
return out
"#;

/// Acknowledges messages this session actually leased. `through` confirms every
/// leased message up to a cursor; otherwise the listed sequence numbers.
pub const ACK: &str = r#"
local P='sb:'
local id,through=ARGV[1],tonumber(ARGV[2])
local ik,lk=P..'inbox:'..id,P..'lease:'..id
local n=0
local function drop(seq) if redis.call('HDEL',lk,seq)==1 then n=n+redis.call('ZREMRANGEBYSCORE',ik,seq,seq) end end
if through>0 then
  for _,seq in ipairs(redis.call('HKEYS',lk)) do if tonumber(seq)<=through then drop(seq) end end
end
for i=3,#ARGV do drop(ARGV[i]) end
return n
"#;

/// {urgent unleased, queued unleased, highest urgent seq, lowest urgent seq's message}
pub const PENDING: &str = r#"
local P='sb:'
local id,now=ARGV[1],tonumber(ARGV[2])
local all=redis.call('ZRANGE',P..'inbox:'..id,0,-1,'WITHSCORES')
local u,q,hi,first=0,0,'0',''
for i=1,#all,2 do
  local l=tonumber(redis.call('HGET',P..'lease:'..id,all[i+1]) or '0')
  if l<=now then
    if string.sub(all[i],1,1)=='U' then u=u+1 hi=all[i+1] if first=='' then first=string.sub(all[i],2) end
    else q=q+1 end
  end
end
return {tostring(u),tostring(q),hi,first}
"#;
