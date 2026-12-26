//! Event replay is byte bounded. Subscribers hold cursors, never private queues.
//! A watch update wakes sleepers only when the sequence actually advances.
use crate::{RpcStream,now};
use mpt_protocol::{host::{HostEvent,LogEntry},json_to_struct};
use parking_lot::Mutex;
use prost::Message;
use serde_json::Value;
use std::{collections::VecDeque,sync::Arc};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Ring<T>{
    entries:VecDeque<(u64,usize,Arc<T>)>,
    seq:u64,
    bytes:usize
}
pub struct Journal<T>{
    ring:Mutex<Ring<T>>,
    changed:watch::Sender<u64>,
    max_count:usize,
    max_bytes:usize
}

impl<T:Message+Default+'static> Journal<T>{
    pub fn new(max_count:usize,max_bytes:usize)->Arc<Self>{
        Arc::new(Self{ring:Mutex::default(),changed:watch::channel(0).0,max_count,max_bytes})
    }

    fn append(&self,build:impl FnOnce(u64)->T)->u64{
        let mut ring=self.ring.lock();
        let seq=ring.seq+1;
        let value=Arc::new(build(seq));
        let bytes=value.encoded_len();
        if bytes>self.max_bytes{return ring.seq}
        ring.seq=seq;
        ring.entries.push_back((seq,bytes,value));
        ring.bytes+=bytes;
        while ring.entries.len()>self.max_count||ring.bytes>self.max_bytes{
            if let Some((_,size,_))=ring.entries.pop_front(){ring.bytes-=size}
        }
        self.changed.send_replace(seq);
        seq
    }
    pub fn seq(&self)->u64{*self.changed.borrow()}
    pub fn stream(self:&Arc<Self>,last:u64,stop:CancellationToken,accept:impl Fn(&T)->bool+Send+'static)->RpcStream<T>
    where T:Clone {
        let journal=self.clone();
        let mut changed=self.changed.subscribe();
        let mut cursor=if last>self.seq(){0}else{last};
        Box::pin(async_stream::try_stream!{
            loop{
                if stop.is_cancelled(){break}
                changed.borrow_and_update();
                let next={
                    let ring=journal.ring.lock();
                    let first=ring.entries.front().map(|v|v.0).unwrap_or(1);
                    let index=(cursor+1).saturating_sub(first) as usize;
                    ring.entries.get(index).map(|(seq,_,record)|(*seq,record.clone()))
                };
                if let Some((seq,record))=next{
                    cursor=seq;
                    if accept(&record){yield record.as_ref().clone()}
                }else{
                    tokio::select!{
                        _=stop.cancelled()=>break,
                        result=changed.changed()=>if result.is_err(){break}
                    }
                }
            }
        })
    }
}

impl Journal<HostEvent>{
    pub fn publish(&self,source:&str,topic:&str,payload:Value)->u64{
        self.append(|seq|HostEvent{seq,r#type:topic.into(),source_id:source.into(),time:Some(now()),payload:Some(json_to_struct(&payload))})
    }
}
impl Journal<LogEntry>{
    pub fn log(&self,source:&str,level:&str,message:&str)->u64{
        self.append(|seq|LogEntry{cursor:seq.to_string(),module_id:source.into(),level:level.into(),time:Some(now()),message:message.chars().take(4096).collect()})
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use futures_util::StreamExt;
    use serde_json::json;
    #[tokio::test]
    async fn replay_survives_eviction_and_shutdown(){
        let events=Journal::new(2,4096);
        let stop=CancellationToken::new();
        for i in 1..=3{assert_eq!(events.publish("test","created",json!({"i":i})),i);}
        let mut s=events.stream(0,stop.clone(),|e|e.seq!=3);
        assert_eq!(s.next().await.unwrap().unwrap().seq,2);
        events.publish("test","created",json!({}));
        assert_eq!(s.next().await.unwrap().unwrap().seq,4);
        stop.cancel();
        assert!(s.next().await.is_none());
    }
}
