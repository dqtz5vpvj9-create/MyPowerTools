//! Keep the full-screen break prompt independent of the user's workspace.
//! A core activation can also arrive before the shell has subscribed to events.
use super::{Action, AppControl, App, Desktop, Route, Ui, Value, Window, json};
use mpt_input_monitor::ui::rest_overlay::{
    RestReminderAction, RestReminderWindow, RestReminderState, rest_window_options,
};

pub(super) const REPLY: &str = "@rest";
const SNAPSHOT: &str = "input-monitor.snapshot";
fn window() -> Window { Window::named("input-monitor.rest") }
pub(super) fn matches_route(r:&Route)->bool { r.id=="input-monitor" && r.page=="rest" }

#[derive(Default)]
pub(super) struct Rest {
    pub only: bool,
    pub requested: bool,
    pending: Option<u64>,
    prompt: Option<RestReminderWindow>,
    suppress_countdown: bool,
}

impl Rest {
    pub fn apply(&mut self, topic:&str, data:&Value) {
        let total = data["totalSeconds"].as_i64().unwrap_or(0);
        let left = data["remainingSeconds"].as_i64().unwrap_or(0);
        match topic {
            "desktop.rest.requested" if left>0 && total>0 =>{
                self.pending=None;
                self.requested=false;
                self.suppress_countdown=false;
                self.prompt=Some(RestReminderWindow::new(RestReminderState {
                    remaining_seconds:left.min(total), total_seconds:total,
                    manual:data["manual"].as_bool().unwrap_or(false),
                }));
            }
            "desktop.rest.countdown" if !self.suppress_countdown && total>0=>{
                if let Some(w)=self.prompt.as_mut(){ w.update_remaining(left.clamp(0,total),total); }
            }
            "desktop.rest.dismissed"=>{
                self.prompt=None;
                self.requested=false;
                self.pending=None;
            }
            _=>{}
        }
    }

    pub fn sync(&mut self, app:&mut AppControl<'_>) {
        let open=app.windows().contains(&window());
        if self.prompt.is_some() && !open {
            app.open_window(window(),rest_window_options());
        } else if self.prompt.is_none() && open {
            app.close_window(window());
        }
        if self.only && !self.requested && self.pending.is_none() && self.prompt.is_none(){
            app.quit();
        }
    }
}

impl Desktop {
    pub(super) fn request_rest(&mut self) {
        if self.rest.prompt.is_some() || self.rest.pending.is_some(){return;}
        self.rest.requested=true;
        if self.connected {
            self.rest.requested=false;
            self.rest_command(SNAPSHOT,json!({}));
        }
    }

    fn rest_command(&mut self, command:&str, args:Value){
        self.serial+=1;
        let serial=self.serial;
        let action=Action{route:REPLY.into(),command:command.into(),args,serial};
        if self.tx.try_send(action).is_ok(){
            self.rest.pending=Some(serial);
        }else{
            self.error("休息提醒操作队列已满");
        }
    }

    pub(super) fn rest_reply(&mut self, action:Action, reply:anyhow::Result<Value>){
        if self.rest.pending != Some(action.serial){return;}
        self.rest.pending=None;
        match reply {
            Ok(data) if action.command==SNAPSHOT && data["fatigue"]["isResting"]==true=>{
                self.rest.apply("desktop.rest.requested",&json!({
                    "totalSeconds":data["restTotalSeconds"], "remainingSeconds":data["restRemainingSeconds"]
                }));
            }
            Err(err)=>self.error(format!("休息提醒操作失败 · {err}")),
            _=>{}
        }
    }

    pub(super) fn dismiss_rest(&mut self, action:RestReminderAction){
        if self.rest.prompt.take().is_none(){return;}
        self.rest.suppress_countdown=true;
        match action {
            RestReminderAction::Skip=>self.rest_command("input-monitor.skip",json!({})),
            RestReminderAction::PauseReminders=>self.rest_command("input-monitor.pause",json!({"paused":true})),
            RestReminderAction::Completed=>self.rest_command("input-monitor.rest-done",json!({})),
            RestReminderAction::None=>{}
        }
    }

    pub(super) fn rest_ui(&mut self,ui:&mut Ui<'_>)->bool {
        if ui.window()!=window(){return false;}
        let Some(prompt)=self.rest.prompt.as_mut() else{ui.close_window();return true;};
        prompt.ui(ui);
        let action=prompt.take_action();
        if action!=RestReminderAction::None{self.dismiss_rest(action);}
        true
    }

    pub(super) fn rest_close(&mut self, id:Window) {
        if id==window(){self.dismiss_rest(RestReminderAction::Skip);}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Message;
    #[test]
    fn overlay_closes_without_losing_workspace_or_reopening_on_old_snapshot(){
        let (mut desktop,mut queue)=crate::tests::app();
        desktop.navigate(Route::new("services",""));
        desktop.receive(Message::Activate(Route::new("input-monitor","rest")));
        let snapshot=queue.try_recv().unwrap();
        assert_eq!(snapshot.command,SNAPSHOT);
        desktop.rest.apply("desktop.rest.requested",&json!({"remainingSeconds":24,"totalSeconds":60}));
        let w=desktop.rest.prompt.as_ref().unwrap();
        assert_eq!(w.state().remaining_seconds,24);
        desktop.rest_close(window());
        assert_eq!(queue.try_recv().unwrap().command,"input-monitor.skip");
        desktop.receive(Message::Reply(snapshot,Ok(json!({"fatigue":{"isResting":true},"restTotalSeconds":60,"restRemainingSeconds":40}))));
        assert!(desktop.rest.prompt.is_none());
        assert_eq!(desktop.key(),"services");
        assert!(!desktop.closing);
        assert!(!desktop.pending.contains_key("services"));
    }
}
