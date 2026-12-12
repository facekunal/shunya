use shunya_server::testing::TestServer;

async fn healthz(server: &TestServer) -> u16 {
    let url = format!("{}/healthz", server.url);
    reqwest::get(url).await.unwrap().status().as_u16()
}

#[tokio::test]
async fn healthz_is_200_on_a_fresh_server() {
    let server = TestServer::start().await;

    assert_eq!(healthz(&server).await, 200);
}

#[tokio::test]
async fn servers_do_not_share_a_database_or_data_directory() {
    let (a, b) = tokio::join!(TestServer::start(), TestServer::start());

    assert_ne!(a.database.url, b.database.url);
    assert_ne!(a.data_dir.path(), b.data_dir.path());
    assert_eq!((healthz(&a).await, healthz(&b).await), (200, 200));
}
