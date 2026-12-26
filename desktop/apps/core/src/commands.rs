//! Idempotent command execution independent of any one client connection.
use crate::{now,journal::Journal};
use futures_util::FutureExt;
use mpt_protocol::host::*;
use parking_lot::Mutex;
use prost::Message;
use serde_json::{json,Value};
use sha2::{Digest,Sha256};
use std::{collections::{HashMap,VecDeque},future::Future,panic::AssertUnwindSafe,sync::Arc,time::{Duration,Instant}};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tonic::Status;

const MAX_ENTRIES:usize=1000;
const MAX_LIVE:usize=64;
const MAX_RESPONSE_BYTES:usize=3*1024*1024;
const MAX_CACHE_BYTES:usize=4*1024*1024;
const TTL:Duration=Duration::from_secs(1800);
type Reply=CommandExecutionResponse;
pub type Pending=watch::Receiver<Option<Arc<Reply>>>;

struct Invocation{
    command:String,
    digest:[u8;32],
    cancel:CancellationToken,
    result:Pending,
    completed:Option<Instant>,
    bytes:usize,
}
#[derive(Default)]
struct Table{
    items:HashMap<String,Invocation>,
    history:VecDeque<RuntimeCommandHistoryEntry>,
    live:usize,
    cache_bytes:usize,
    added:u64,
}
impl Table {
    fn prune(&mut self,for_insert:bool){
        while self.cache_bytes>MAX_CACHE_BYTES || for_insert && self.items.len()>=MAX_ENTRIES ||
            self.items.values().any(|item|item.completed.is_some_and(|t|t.elapsed()>=TTL)){
            let oldest=self.items.iter().filter_map(|(k,i)|i.completed.map(|t|(k,t))).min_by_key(|(_,t)|*t).map(|(k,_)|k.clone());
            let Some(key)=oldest else{break};
            if let Some(v)=self.items.remove(&key){self.cache_bytes-=v.bytes;}
        }
    }
}
#[derive(Default)]
pub struct Commands(Mutex<Table>);

impl Commands{
    pub fn history(&self)->(Vec<RuntimeCommandHistoryEntry>,HistoryBufferStats){
        let t=self.0.lock();
        let count=t.history.len();
        let stats=HistoryBufferStats{retained_count:count as u32,retained_bytes:t.history.iter().map(|h|h.encoded_len() as u64).sum(),
           max_entries:MAX_ENTRIES as u32,added_count:t.added,evicted_count:t.added.saturating_sub(count as u64),..Default::default()};
        (t.history.iter().rev().take(100).cloned().collect(),stats)
    }
    pub fn cancel(&self,id:String)->CancelCommandResponse{
        let t=self.0.lock();
        let (accepted,state)=match t.items.get(&id){
            Some(item) if item.completed.is_none()=>{item.cancel.cancel();(true,"cancelling")},
            Some(_)=>(false,"completed"),
            None=>(false,"not_found"),
        };
        CancelCommandResponse{accepted,invocation_id:id,state:state.into(),message:state.into()}
    }
    pub fn cancel_module(&self,module:&str){
        let t=self.0.lock();
        for record in t.history.iter().filter(|r|r.module_id==module&&r.state=="running"){
            if let Some(item)=t.items.get(&record.invocation_id){item.cancel.cancel();}
        }
    }

    /// Enroll under one mutex. Never hold it while running code supplied by a tool.
    pub fn start<W,F>(self:&Arc<Self>,request:ExecuteCommandRequest,module:String,events:Arc<Journal<HostEvent>>,
        logs:Arc<Journal<LogEntry>>,shutdown:CancellationToken,work:W)->Result<Pending,Status>
    where W:FnOnce(CancellationToken)->F+Send+'static,F:Future<Output=anyhow::Result<Value>>+Send+'static{
        let id=request.invocation_id;
        let command=request.command_id;
        if !mpt_catalog::safe_id(&id)||command.len()>256||command.is_empty()||command.chars().any(char::is_control){
            return Err(Status::invalid_argument("invalid invocation or command id"));
        }
        let digest:[u8;32]=Sha256::digest(request.args.unwrap_or_default().encode_to_vec()).into();
        let token=shutdown.child_token();
        let (tx,rx)=watch::channel(None);
        {
            let mut t=self.0.lock();
            t.prune(false);
            if let Some(item)=t.items.get(&id){
                if item.command!=command||item.digest!=digest{
                    return Err(Status::already_exists("invocation already associated with a different request"))
                }
                return Ok(item.result.clone());
            }
            if t.live>=MAX_LIVE{return Err(Status::resource_exhausted("too many active commands"))}
            t.prune(true);
            t.live+=1;
            t.added+=1;
            t.items.insert(id.clone(),Invocation{command:command.clone(),digest,cancel:token.clone(),result:rx.clone(),completed:None,bytes:0});
            if t.history.len()>=MAX_ENTRIES{
                if let Some(index)=t.history.iter().position(|r|r.state!="running"){t.history.remove(index);}
            }
            t.history.push_back(RuntimeCommandHistoryEntry{invocation_id:id.clone(),command_id:command.clone(),module_id:module.clone(),
                started_at:Some(now()),state:"running".into(),..Default::default()});
        }
        events.publish(&module,"command.started",json!({"invocationId":id,"commandId":command,"state":"running"}));
        let engine=self.clone();
        tokio::spawn(async move{
            let operation=AssertUnwindSafe(work(token.clone())).catch_unwind();
            tokio::pin!(operation);
            let reply=tokio::select!{
                biased;
                _=token.cancelled()=>{
                    // Give cooperative backends a bounded opportunity to reap
                    // child processes and release leases before reporting.
                    if command.starts_with("adb-forwarder.")||command.starts_with("ddns."){
                        let _=tokio::time::timeout(Duration::from_secs(2),operation.as_mut()).await;
                    }
                    error(&id,"cancelled","MPT_COMMAND_CANCELLED","已取消".into())
                },
                output=operation.as_mut()=>match output{
                    Ok(Ok(value))=>{
                        let summary=match value{Value::String(s)=>s,other=>other.to_string()};
                        if summary.len()>MAX_RESPONSE_BYTES{
                            error(&id,"failed","MPT_OUTPUT_LIMIT","结果过大，请缩小查询范围".into())
                        }else{Reply{invocation_id:id.clone(),state:"succeeded".into(),log_cursor:command.clone(),summary,..Default::default()}}
                    },
                    Ok(Err(e))=>error(&id,"failed","MPT_COMMAND_FAILED",format!("{e}")),
                    Err(_)=>error(&id,"failed","MPT_COMMAND_PANIC","工具意外中止".into())
                }
            };
            let bytes=reply.encoded_len();
            let state=reply.state.clone();
            {
                let mut t=engine.0.lock();
                t.live-=1;
                t.cache_bytes+=bytes;
                if let Some(item)=t.items.get_mut(&id){
                    item.completed=Some(Instant::now());
                    item.bytes=bytes;
                }
                if let Some(record)=t.history.iter_mut().rev().find(|h|h.invocation_id==id&&h.state=="running"){
                    record.state=state.clone();
                    record.summary=history_summary(&reply);
                    record.original_bytes=bytes as u64;
                    record.retained_bytes=record.encoded_len() as u64;
                }
                tx.send_replace(Some(Arc::new(reply)));
                t.prune(false);
            }
            logs.log(&module,if state=="failed"{"error"}else{"info"},&format!("{command} [{id}] {state}"));
            events.publish(&module,"command.completed",json!({"invocationId":id,"commandId":command,"state":state}));
        });
        Ok(rx)
    }
}

pub async fn finish(mut pending:Pending)->Result<Reply,Status>{
    let reply=pending.wait_for(Option::is_some).await.map_err(|_|Status::internal("command channel closed"))?;
    Ok(reply.as_deref().expect("completed").clone())
}
fn error(id:&str,state:&str,code:&str,message:String)->Reply{
    let message:String=message.chars().take(2048).collect();
    Reply{invocation_id:id.to_owned(),state:state.into(),summary:message.clone(),error_code:code.into(),error_message:message,..Default::default()}
}

fn history_summary(reply:&Reply)->String{
    const MAX_HISTORY_SUMMARY_CHARS:usize=240;
    if reply.state!="succeeded"{
        let raw=if !reply.error_message.is_empty(){reply.error_message.as_str()}else{reply.error_code.as_str()};
        return raw.chars().take(MAX_HISTORY_SUMMARY_CHARS).collect();
    }
    let trimmed=reply.summary.trim();
    if trimmed.is_empty(){
        return "已完成".to_owned();
    }
    if let Ok(Value::Object(map))=serde_json::from_str::<Value>(trimmed){
        for key in ["message","Message","summary","Summary","detail","Detail","status","Status","state","State"]{
            if let Some(text)=map.get(key).and_then(Value::as_str).map(str::trim).filter(|s|!s.is_empty()){
                return text.chars().take(MAX_HISTORY_SUMMARY_CHARS).collect();
            }
        }
    }
    trimmed.chars().take(MAX_HISTORY_SUMMARY_CHARS).collect()
}

#[cfg(test)]
mod tests{
    use super::*;
    fn start<F:Future<Output=anyhow::Result<Value>>+Send+'static>(c:&Arc<Commands>,id:&str,command:&str,f:F)->Result<Pending,Status>{
        c.start(ExecuteCommandRequest{invocation_id:id.into(),command_id:command.into(),..Default::default()},"test".into(),
            Journal::new(10,10000),Journal::new(10,10000),CancellationToken::new(),move |_|f)
    }
    #[tokio::test]
    async fn shared_completion_survives_disconnect_and_rejects_changed_arguments(){
        let c=Arc::new(Commands::default());
        drop(start(&c,"id","x",async{Ok(json!({"value":"private"}))}).unwrap());
        let r=finish(start(&c,"id","x",async{panic!("same operation executed twice")}).unwrap()).await.unwrap();
        assert_eq!(r.summary,r#"{"value":"private"}"#);
        assert!(start(&c,"id","y",async{Ok(Value::Null)}).is_err());
        let (history,stats)=c.history();
        assert_eq!(stats.added_count,1);
        assert!(!history[0].summary.is_empty());
    }
    #[tokio::test]
    async fn cancellation_reaches_backend_before_acknowledgement(){
        let c=Arc::new(Commands::default());
        let (ready,started)=tokio::sync::oneshot::channel();
        let (release,mut released)=tokio::sync::oneshot::channel();
        let p=c.start(ExecuteCommandRequest{invocation_id:"coop".into(),command_id:"adb-forwarder.test".into(),..Default::default()},
            "test".into(),Journal::new(10,10000),Journal::new(10,10000),CancellationToken::new(),move|cancel|async move{
                ready.send(()).unwrap();
                cancel.cancelled().await;
                release.send(()).unwrap();
                Ok(Value::Null)
            }).unwrap();
        started.await.unwrap();
        assert!(c.cancel("coop".into()).accepted);
        assert_eq!(finish(p).await.unwrap().state,"cancelled");
        assert!(released.try_recv().is_ok());
    }
    #[tokio::test]
    async fn cancellation_and_panic_are_local(){
        let c=Arc::new(Commands::default());
        let slow=start(&c,"a","slow",std::future::pending()).unwrap();
        let bad=start(&c,"b","bad",async{panic!("tool crashed")}).unwrap();
        assert!(c.cancel("a".into()).accepted);
        assert_eq!(finish(slow).await.unwrap().state,"cancelled");
        assert_eq!(finish(bad).await.unwrap().error_code,"MPT_COMMAND_PANIC");
        assert!(!c.cancel("a".into()).accepted);
    }
}
