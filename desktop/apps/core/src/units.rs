//! The original service-manager socket is a second view of the same core.
//! A tool's scope comes from the transport metadata. A body cannot widen it.
use crate::{RpcStream, time};
use mpt_protocol::{caller_tool_id, json_to_struct, service as wire};
use mpt_supervisor as sup;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};
use wire::service_manager_server::ServiceManager;

#[derive(Clone)]
pub(crate) struct Units {
    pub supervisor: sup::Supervisor,
    pub shutdown: CancellationToken,
}

pub(crate) fn failure(e:sup::SupervisorError)->Status {
    use sup::SupervisorError::*;
    let msg=e.to_string();
    match e {
        UnitNotFound{..}=>Status::not_found(msg),
        ScopeDenied{..}=>Status::permission_denied(msg),
        InvalidUnitId{..}|InvalidSpec{..}|UnitIdMismatch{..}=>Status::invalid_argument(msg),
        ShuttingDown=>Status::unavailable(msg),
        MissingFactory{..}=>Status::failed_precondition(msg),
        _=>Status::internal(msg),
    }
}
fn scope<T>(request:&Request<T>)->Result<Option<&str>,Status>{
    let m=request.metadata();
    let id=caller_tool_id(m);
    if m.contains_key(mpt_protocol::CALLER_TOOL_HEADER) && !id.is_some_and(mpt_catalog::safe_id){
        return Err(Status::permission_denied("invalid tool identity"));
    }
    Ok(id)
}

fn host<T>(request:&Request<T>)->Result<(),Status>{
    if scope(request)?.is_some(){return Err(Status::permission_denied("host only"));}
    Ok(())
}

pub(crate) fn snapshot(s:sup::Snapshot)->wire::UnitSnapshot{
    use sup::UnitState as S;
    use wire::UnitState as W;
    let state=match s.state{
        S::Inactive=>W::Inactive, S::Activating=>W::Activating,
        S::Active=>W::Active,S::Degraded=>W::Degraded,S::Failed=>W::Failed,S::Deactivating=>W::Deactivating,
    };
    wire::UnitSnapshot{
        state:state as i32, uptime:s.uptime().and_then(|d|d.try_into().ok()),
        unit_id:s.unit_id,tool_id:s.tool_id,display_name:s.display_name,
        pid:s.pid as i32,generation:s.generation,started_at:s.started_at.as_deref().and_then(time),
        version:s.version,autostart:s.autostart,restart_policy:s.restart_policy.summary(),
        restart_count:s.restart_count as i32,last_error:s.last_error.unwrap_or_default(),
        readiness:Some(wire::UnitReadiness{ok:s.readiness.ok,message:s.readiness.message,
            kind:s.readiness.kind.as_str().into(),address:s.readiness.address,timeout:s.readiness.timeout.try_into().ok()}),
        exit_code:s.exit_code.unwrap_or_default(),event_seq:s.event_seq,
        execution_mode:match s.kind{sup::UnitKind::Embedded=>"embedded",sup::UnitKind::External=>"process"}.into()
    }
}
fn requested_scope(r:&Request<wire::UnitOpRequest>)->Result<Option<&str>,Status>{
    let identity=scope(r)?;
    let body=r.get_ref().caller_tool_id.as_str();
    if body.is_empty(){return Ok(identity);}
    if !mpt_catalog::safe_id(body)||identity.is_some_and(|id|id!=body){
        return Err(Status::permission_denied("conflicting caller identity"))
    }
    Ok(Some(body))
}

#[tonic::async_trait]
impl ServiceManager for Units {
    type TailLogsStream=RpcStream<wire::LogEntry>;
    type SubscribeUnitEventsStream=RpcStream<wire::UnitEvent>;

    async fn list_units(&self,r:Request<wire::ListUnitsRequest>)->Result<Response<wire::ListUnitsResponse>,Status>{
        let q=r.get_ref();
        let units=self.supervisor.list_filtered(scope(&r)?,None).into_iter()
            .filter(|s|q.tool_id.is_empty()||q.tool_id==s.tool_id).map(snapshot)
            .filter(|s|q.state==0||q.state==s.state).collect();
        Ok(Response::new(wire::ListUnitsResponse{units}))
    }
    async fn get_unit(&self,r:Request<wire::GetUnitRequest>)->Result<Response<wire::UnitSnapshot>,Status>{
        self.supervisor.snapshot_scoped(&r.get_ref().unit_id,scope(&r)?).map(snapshot).map(Response::new).map_err(failure)
    }
    async fn start(&self,r:Request<wire::UnitOpRequest>)->Result<Response<wire::UnitSnapshot>,Status>{
        self.supervisor.start_scoped(&r.get_ref().unit_id,requested_scope(&r)?).await.map(snapshot).map(Response::new).map_err(failure)
    }
    async fn stop(&self,r:Request<wire::UnitOpRequest>)->Result<Response<wire::UnitSnapshot>,Status>{
        self.supervisor.stop_scoped(&r.get_ref().unit_id,requested_scope(&r)?).await.map(snapshot).map(Response::new).map_err(failure)
    }
    async fn restart(&self,r:Request<wire::UnitOpRequest>)->Result<Response<wire::UnitSnapshot>,Status>{
        self.supervisor.restart_scoped(&r.get_ref().unit_id,requested_scope(&r)?).await.map(snapshot).map(Response::new).map_err(failure)
    }
    async fn reload(&self,r:Request<wire::ReloadRequest>)->Result<Response<wire::ReloadResponse>,Status>{
        host(&r)?;
        let n=self.supervisor.reconcile().await.map_err(failure)?;
        Ok(Response::new(wire::ReloadResponse{unit_count:n as u32}))
    }
    async fn tail_logs(&self,r:Request<wire::TailLogsRequest>)->Result<Response<Self::TailLogsStream>,Status>{
        let q=r.get_ref();
        let count=if q.tail_lines==0{sup::DEFAULT_TAIL_LINES}else{q.tail_lines as usize};
        let mut logs=self.supervisor.subscribe_logs(&q.unit_id,count.min(sup::DEFAULT_LOG_CAPACITY),scope(&r)?,self.shutdown.child_token()).map_err(failure)?;
        let stream=async_stream::try_stream!{
            while let Some(item)=logs.next().await{
                match item{
                    sup::LogItem::Entry(e)=>yield wire::LogEntry{time:time(&e.time),level:e.level.as_str().into(),category:e.category,message:e.message,stream:e.stream.as_str().into()},
                    sup::LogItem::Lagged{dropped}=>yield wire::LogEntry{level:"warning".into(),message:format!("{dropped} lines evicted"),..Default::default()},
                }
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }
    async fn subscribe_unit_events(&self,r:Request<wire::SubscribeUnitEventsRequest>)->Result<Response<Self::SubscribeUnitEventsStream>,Status>{
        let q=r.get_ref();
        let mut events=self.supervisor.subscribe_events(q.last_event_seq,Some(&q.unit_id),scope(&r)?,self.shutdown.child_token()).map_err(failure)?;
        let stream=async_stream::try_stream!{
            while let Some(item)=events.next().await{
                match item{
                    sup::EventItem::Event(e)=>yield wire::UnitEvent{seq:e.seq,unit_id:e.unit_id,r#type:e.event_type.as_str().into(),time:time(&e.time),payload:Some(json_to_struct(&e.payload))},
                    sup::EventItem::Lagged{dropped}=>Err(Status::out_of_range(format!("{dropped} events evicted, refresh snapshot")))?,
                }
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }
    async fn shutdown(&self,r:Request<wire::ShutdownRequest>)->Result<Response<wire::ShutdownResponse>,Status>{
        host(&r)?;
        self.shutdown.cancel();
        Ok(Response::new(wire::ShutdownResponse{ok:true}))
    }
}
