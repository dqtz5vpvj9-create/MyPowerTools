use super::*;
use cpui::{Context as FrameContext,Offscreen};

fn fixture()->Value{
    let tools=mpt_catalog::desktop_tools().map(|t|{
        let routes=t.pages.iter().map(|p|json!({"id":p.id,"title":p.title,"kind":p.kind})).collect::<Vec<_>>();
        json!({"id":t.id,"title":t.title,"primary":t.primary,"routes":routes,"module":t.module,
            "enabled":true,"state":"ready","category":t.category,"icon":t.icon,"description":t.description})
    }).collect::<Vec<_>>();
    let commands=mpt_catalog::desktop_tools().flat_map(|t|
        t.commands.iter().map(|command|{
            let mut c=command.clone();c["module"]=json!(t.module);c
        })).collect::<Vec<_>>();
    json!({"tools":tools,"commands":commands,"connected":true,"unread":0,"favorites":["file-transfer","remote-notifications","screenease"],
           "recent":["adb-forwarder","remote-commands","file-transfer"],"theme":"system",
           "notifications":[],"services":[],"activity":[],"tasks":[],"alerts":[],"diagnostics":{"connected":true}})
}

pub(super) fn app()->(Desktop,async_queue::Receiver<Action>){
    let (tx,rx)=async_queue::channel(80);
    let mut app=Desktop::new(Route::new("home",""),tx,"system".into(),"standard".into());
    app.receive(Message::Snapshot(fixture()));
    (app,rx)
}
#[test]
fn route_parsing_keeps_local_commands_scoped(){
    let route=Options::try_parse_from(["MyPowerTools","--surface","tool","--tool","adb-forwarder","--route","settings"]).unwrap().route().unwrap();
    assert_eq!(route.page,"settings");
    let (mut app,mut queue)=app();
    app.navigate(route);
    assert_eq!(queue.try_recv().unwrap().command,"opened");
    assert_eq!(queue.try_recv().unwrap().command,"adb-forwarder.state");
    app.intent(("getSettings".into(),json!({})));
    assert_eq!(queue.try_recv().unwrap().command,"adb-forwarder.getSettings");
    assert!(Options::try_parse_from(["MyPowerTools","--tool","../escape"]).unwrap().route().is_err());
    assert!(Options::try_parse_from(["MyPowerTools","file:///C:/invalid"]).unwrap().route().is_err());
}

#[test]
fn stale_results_do_not_replace_newer_pages(){
    let (mut app,mut queue)=app();
    app.navigate(Route::new("screenshot",""));
    let _=queue.try_recv().unwrap();
    let first=queue.try_recv().unwrap();
    app.send("screenshot.settings.get",json!({}));
    let second=queue.try_recv().unwrap();
    app.receive(Message::Reply(first,Ok(json!({"old":true}))));
    assert!(app.local["screenshot"]["old"].is_null());
    app.navigate(Route::new("paste-image",""));
    app.receive(Message::Reply(second,Ok(json!({"settings":{"active":true}}))));
    assert_eq!(app.key(),"paste-image");
    assert_eq!(app.local["screenshot"]["settings"]["active"],true);
    assert!(app.local["paste-image"]["settings"].is_null());
    for t in mpt_catalog::desktop_tools(){app.navigate(Route::new(&t.id,""));}
    assert!(app.local.len()<=4);
}
#[test]
fn favorites_palette_and_offline_actions(){
    let (mut app,mut queue)=app();
    assert_eq!(app.tool("file-transfer").unwrap()["favorite"],true);
    app.intent(("favorite".into(),json!({"id":"file-transfer"})));
    let edit=queue.try_recv().unwrap();
    assert_eq!(edit.args["favorite"],false);
    app.receive(Message::Reply(edit,Ok(json!({"favorites":[]}))));
    assert_eq!(app.tool("file-transfer").unwrap()["favorite"],false);
    app.navigate(Route::new("services",""));
    app.intent(("palette".into(),json!({})));
    assert_eq!(app.key(),"palette");
    app.intent(("close".into(),json!({})));
    assert_eq!(app.key(),"services");
    app.receive(Message::Offline("lost".into()));
    app.intent(("service.start".into(),json!({"id":"ddns.service"})));
    assert!(queue.try_recv().is_err());
    app.intent(("refresh".into(),json!({})));
    assert_eq!(queue.try_recv().unwrap().command,"refresh");
}
#[test]
fn every_internal_route_paints_in_both_appearances(){
    std::thread::Builder::new().stack_size(8*1024*1024).spawn(||{
        let mut blank=Vec::new();
        for dark in [false,true]{
            let (mut app,mut queue)=app();
            let mut theme=if dark{mpt_workspace::dark_theme()}else{mpt_workspace::light_theme()};
            theme.motion=0.;
            let mut ctx=FrameContext::new(theme);
            let mut target=Offscreen::new(1180.,760.,1.).unwrap();
            let routes=pages::BUILTINS.iter().map(|id|Route::new(id,"")).chain(
                mpt_catalog::desktop_tools().flat_map(|t|t.pages.iter().filter(|p|p.kind!="web").map(move |p|Route::new(&t.id,&p.id)))
            );
            for r in routes{
                let tag=if r.page.is_empty(){r.id.clone()}else{format!("{}-{}",r.id,r.page)};
                app.navigate(r);
                while queue.try_recv().is_ok(){}
                for _ in 0..3{ctx.frame(&mut target,&mut app);}
                let snap=target.snapshot();
                // Keep the sidebar, top bar and footer out of the test. They
                // paint even if the actual CPUI view has collapsed to zero.
                let width=snap.width as usize;
                let height=snap.height as usize;
                let mut colors=std::collections::HashSet::new();
                for row in snap.pixels.chunks_exact(width).take(height-48).skip(65){
                    colors.extend(row[234..width-19].iter().copied());
                    if colors.len()>=64{break;}
                }
                if colors.len()<64{blank.push(format!("{tag} dark={dark}"));}
                assert!(ctx.accessibility().nodes.len()>5,"missing accessibility tree for {tag}");
                if let Some(dir)=std::env::var_os("MPT_TEST_RENDER_DIR"){
                    let dir=PathBuf::from(dir);
                    std::fs::create_dir_all(&dir).unwrap();
                    let file=std::fs::File::create(dir.join(format!("{tag}-{}.png",if dark{"dark"}else{"light"}))).unwrap();
                    let mut enc=png::Encoder::new(file,snap.width as u32,snap.height as u32);
                    enc.set_color(png::ColorType::Rgb);
                    enc.set_depth(png::BitDepth::Eight);
                    let mut writer=enc.write_header().unwrap();
                    let bytes:Vec<u8>=snap.pixels.iter().flat_map(|p|[((p>>16)&255) as u8,((p>>8)&255) as u8,(p&255) as u8]).collect();
                    writer.write_image_data(&bytes).unwrap();
                }
            }
        }
        assert!(blank.is_empty(), "blank content: {blank:?}");
    }).unwrap().join().unwrap();
}

#[test]
fn completed_request_cannot_be_overwritten_by_a_late_reply(){
    let (mut app, mut queue)=app();
    app.navigate(Route::new("screenshot",""));
    let _=queue.try_recv().unwrap();
    let old=queue.try_recv().unwrap();
    app.send("screenshot.settings.get",json!({}));
    let new=queue.try_recv().unwrap();
    app.receive(Message::Reply(new,Ok(json!({"name":"fresh"}))));
    app.receive(Message::Reply(old,Ok(json!({"name":"stale"}))));
    assert_eq!(app.local["screenshot"]["name"],"fresh");
    assert_eq!(app.local["screenshot"]["_busy"],false);
}
